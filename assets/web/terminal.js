// A terminal screen for the integrated shell: enough of xterm (colours, cursor movement, scroll regions, the
// alternate screen, wide characters) for shells, git, test runners and full-screen programs like less, vim or htop.
// Plain JavaScript with no dependency, like the rest of the page. The screen model has no DOM in it, so it is
// tested on its own; render() draws it.
(() => {
  const BASE16 = ["#1e1e1e", "#cd3131", "#0dbc79", "#e5e510", "#2472c8", "#bc3fbc", "#11a8cd", "#e5e5e5",
    "#666666", "#f14c4c", "#23d18b", "#f5f543", "#3b8eea", "#d670d6", "#29b8db", "#ffffff"];
  const palette = (n) => {
    if (n < 16) return BASE16[n];
    if (n < 232) {
      const v = [0, 95, 135, 175, 215, 255], i = n - 16;
      return `rgb(${v[Math.floor(i / 36)]},${v[Math.floor(i / 6) % 6]},${v[i % 6]})`;
    }
    const g = 8 + (n - 232) * 10;
    return `rgb(${g},${g},${g})`;
  };
  // the characters that take two columns: CJK, Hangul, fullwidth forms and most emoji
  const wide = (code) => code >= 0x1100 && (code <= 0x115f || code === 0x2329 || code === 0x232a
    || (code >= 0x2e80 && code <= 0xa4cf && code !== 0x303f) || (code >= 0xac00 && code <= 0xd7a3)
    || (code >= 0xf900 && code <= 0xfaff) || (code >= 0xfe30 && code <= 0xfe4f) || (code >= 0xff00 && code <= 0xff60)
    || (code >= 0xffe0 && code <= 0xffe6) || (code >= 0x1f300 && code <= 0x1f64f) || (code >= 0x1f900 &&
      code <= 0x1f9ff)
    || (code >= 0x20000 && code <= 0x3fffd));
  // Combining marks do not advance the cursor. Bound the text retained in one cell, in UTF-16 code units.
  const MAX_CELL_UNITS = 64;
  const blank = (attr) => ({ ch: " ", attr });
  const PLAIN = Object.freeze({ fg: null, bg: null, bold: false, dim: false, italic: false, underline: false,
    inverse: false });
  // Intern frozen attribute objects so STYLE_CACHE hits ~99.9% and rowRuns compares styles by identity.
  const ATTR_CACHE = new Map();
  function internAttr(a) {
    if (!a.fg && !a.bg && !a.bold && !a.dim && !a.italic && !a.underline && !a.inverse) return PLAIN;
    const key = `${a.fg || ""}|${a.bg || ""}|${(a.bold ? 1 : 0) | (a.dim ? 2 : 0) | (a.italic ? 4 : 0)
      | (a.underline ? 8 : 0) | (a.inverse ? 16 : 0)}`;
    let hit = ATTR_CACHE.get(key);
    if (hit) return hit;
    hit = Object.freeze({ fg: a.fg, bg: a.bg, bold: a.bold, dim: a.dim, italic: a.italic,
      underline: a.underline, inverse: a.inverse });
    if (ATTR_CACHE.size >= 4096) ATTR_CACHE.clear();
    ATTR_CACHE.set(key, hit);
    return hit;
  }

  class Screen {
    constructor(rows = 24, cols = 80, respond = () => {}) {
      this.respond = respond;                 // what the terminal answers (cursor position, device attributes)
      this.scrollbackMax = 3000;
      this._nextRowId = 1;
      this.rows = rows; this.cols = cols;
      this.reset();
    }
    reset() {
      this.attr = PLAIN;
      this.main = this.grid(this.rows);
      this.alt = null;
      this.lines = this.main;
      this._sbBuf = [];
      this._sbHead = 0;
      this._sbLen = 0;
      this._sbRev = (this._sbRev || 0) + 1;
      this._sbClearRev = (this._sbClearRev || 0) + 1;
      this.x = 0; this.y = 0; this.pendingWrap = false;
      this.top = 0; this.bottom = this.rows - 1;
      this.saved = { x: 0, y: 0, attr: PLAIN };
      this.mainSaved = null;                  // the main screen's saved cursor while the alternate screen is shown
      this.cursorVisible = true; this.appCursor = false; this.bracketedPaste = false;
      this.state = "text"; this.params = ""; this.osc = "";
      this.title = "";
      this.version = (this.version || 0) + 1;
    }
    get scrollback() {
      const out = new Array(this._sbLen);
      const cap = this._sbBuf.length;
      for (let i = 0; i < this._sbLen; i++) out[i] = this._sbBuf[(this._sbHead + i) % cap];
      return out;
    }
    _sbAt(i) {
      return this._sbBuf[(this._sbHead + i) % this._sbBuf.length];
    }
    _sbPush(line) {
      const max = this.scrollbackMax;
      if (max <= 0) return null;
      this._sbRev++;
      // Growing the window pops rows without shrinking the ring. Fill those slots before appending.
      if (this._sbLen < this._sbBuf.length) {
        const idx = (this._sbHead + this._sbLen) % this._sbBuf.length;
        this._sbBuf[idx] = line;
        this._sbLen++;
        return null;
      }
      if (this._sbBuf.length < max && this._sbHead === 0) {
        this._sbBuf.push(line);
        this._sbLen++;
        return null;
      }
      const evicted = this._sbBuf[this._sbHead];
      this._sbBuf[this._sbHead] = line;
      this._sbHead = (this._sbHead + 1) % this._sbBuf.length;
      return evicted;
    }
    _sbPop() {
      if (this._sbLen === 0) return null;
      this._sbRev++;
      this._sbLen--;
      const idx = (this._sbHead + this._sbLen) % this._sbBuf.length;
      const line = this._sbBuf[idx];
      this._sbBuf[idx] = undefined;
      return line;
    }
    _sbClear() {
      this._sbBuf = [];
      this._sbHead = 0;
      this._sbLen = 0;
      this._sbRev++;
      this._sbClearRev++;
    }
    grid(n) { return Array.from({ length: n }, () => this.row()); }
    row(fillAttr = PLAIN, reuse = null) {
      if (reuse && reuse.length === this.cols) {
        for (let i = 0; i < this.cols; i++) {
          const cell = reuse[i];
          cell.ch = " ";
          cell.attr = fillAttr;
        }
        reuse._id = this._nextRowId++;
        reuse._rev = 0;
        return reuse;
      }
      const cells = new Array(this.cols);
      for (let i = 0; i < this.cols; i++) cells[i] = blank(fillAttr);
      cells._id = this._nextRowId++;
      cells._rev = 0;
      return cells;
    }
    resize(rows, cols) {
      rows = Math.max(2, rows | 0); cols = Math.max(10, cols | 0);
      if (rows === this.rows && cols === this.cols) return;
      const widthChanged = this.cols !== cols;
      const fitLine = (line) => {
        if (widthChanged) {
          while (line.length < cols) line.push(blank(PLAIN));
          line._rev = (line._rev || 0) + 1;
        }
      };
      this.cols = cols;
      for (const line of this.main) fitLine(line);
      for (let i = 0; i < this._sbLen; i++) fitLine(this._sbAt(i));
      if (this._sbLen > 0) { this._sbRev++; this._sbClearRev++; }
      if (this.alt) for (const line of this.alt) fitLine(line);
      const adjust = (lines, isMain) => {
        const cursor = isMain && this.alt ? this.mainSaved : this;
        while (lines.length > rows) {
          // nothing redraws a main screen hidden by the alternate one, so it gives up empty rows before output
          const spare = isMain && this.alt && cursor.y < lines.length - 1 && lines.at(-1).every((c) => c.ch === " ");
          // keep the cursor's line in sight: the lines above it go to the scrollback first
          if (cursor.y > 0 && !spare) {
            const gone = lines.shift();
            if (isMain) this._sbPush(gone);
            cursor.y -= 1;
          } else lines.pop();
        }
        while (lines.length < rows) {
          if (isMain && this._sbLen) { lines.unshift(this._sbPop()); cursor.y++; }
          else lines.push(this.row());
        }
      };
      adjust(this.main, true);
      if (this.alt) {
        adjust(this.alt, false);
        // Only the program using the alternate screen will redraw clipped output.
        if (widthChanged) for (const line of this.alt) this.trim(line);
      }
      this.rows = rows; this.top = 0; this.bottom = rows - 1;
      this.x = Math.min(this.x, cols - 1); this.y = Math.min(this.y, rows - 1); this.pendingWrap = false;
      // a cursor saved before the resize (ESC 7, CSI s, the alternate screen) is restored onto this screen
      for (const saved of [this.saved, this.mainSaved]) {
        if (saved) { saved.x = Math.min(saved.x, cols - 1); saved.y = Math.min(saved.y, rows - 1); }
      }
      this.version++;
    }
    scrollUp(n = 1, top = this.top, bottom = this.bottom) {
      const bg = this.bgOnly();
      for (let i = 0; i < n; i++) {
        const gone = this.lines.splice(top, 1)[0];
        let reuse = gone;
        if (this.lines === this.main && top === 0) reuse = this._sbPush(gone);
        this.lines.splice(bottom, 0, this.row(bg, reuse));
      }
    }
    scrollDown(n = 1, top = this.top, bottom = this.bottom) {
      const bg = this.bgOnly();
      for (let i = 0; i < n; i++) {
        const gone = this.lines.splice(bottom, 1)[0];
        this.lines.splice(top, 0, this.row(bg, gone));
      }
    }
    bgOnly() { return this.attr.bg === null ? PLAIN : internAttr({ ...PLAIN, bg: this.attr.bg }); }
    newline() {
      if (this.y === this.bottom) this.scrollUp();
      else if (this.y < this.rows - 1) this.y++;
    }
    // Hide the clipped part of a main-screen or scrollback row until it fits again. A redraw supersedes it.
    visible(line) {
      if (line.length <= this.cols) return line;
      const cells = line.slice(0, this.cols + 1);
      this.trim(cells);
      return cells;
    }
    trim(line) {
      if (line.length <= this.cols) return;
      if (line[this.cols].ch === "") line[this.cols - 1] = blank(PLAIN);
      line.length = this.cols;
    }
    put(ch) {
      const code = ch.codePointAt(0);
      if (code >= 0x300 && /[\p{Mn}\p{Me}]/u.test(ch)) {
        // A leading mark has no base. In particular, never overwrite the first character after CR.
        if (!this.pendingWrap && this.x === 0) return;
        const line = this.lines[this.y];
        // At the margin x still points to the last cell; a wide glyph stores its text in its first cell.
        let at = this.pendingWrap ? this.x : this.x - 1;
        if (line[at]?.ch === "") at--;
        const cell = line[at];
        if (cell && cell.ch.length + ch.length <= MAX_CELL_UNITS) {
          cell.ch += ch;
          line._rev++;
        }
        return;
      }
      const width = wide(code) ? 2 : 1;
      if (this.pendingWrap || this.x + width > this.cols) {
        this.x = 0; this.newline();
        this.pendingWrap = false;
      }
      const line = this.lines[this.y];
      this.trim(line);
      this.splitWide(line, this.x);
      this.splitWide(line, this.x + width);
      const cell = line[this.x];
      cell.ch = ch;
      cell.attr = this.attr;
      if (width === 2 && this.x + 1 < this.cols) {
        const next = line[this.x + 1];
        next.ch = "";
        next.attr = this.attr;
      }
      line._rev = (line._rev || 0) + 1;
      this.x += width;
      if (this.x >= this.cols) { this.x = this.cols - 1; this.pendingWrap = true; }
    }
    write(data) {
      const str = String(data);
      const len = str.length;
      let i = 0;
      while (i < len) {
        if (this.state === "text") {
          const code = str.charCodeAt(i);
          if (code >= 0x20 && code <= 0x7e) {
            if (this.pendingWrap || this.x >= this.cols) {
              this.x = 0; this.newline(); this.pendingWrap = false;
            }
            const line = this.lines[this.y];
            this.trim(line);
            this.splitWide(line, this.x);
            const attr = this.attr;
            const cols = this.cols;
            let x = this.x;
            while (i < len && x < cols) {
              const c = str.charCodeAt(i);
              if (c < 0x20 || c > 0x7e) break;
              const cell = line[x];
              cell.ch = str[i];
              cell.attr = attr;
              x++;
              i++;
            }
            // The last ASCII cell may have overwritten the start of a wide glyph.
            if (line[x]?.ch === "") line[x] = blank(this.bgOnly());
            line._rev = (line._rev || 0) + 1;
            if (x >= cols) { this.x = cols - 1; this.pendingWrap = true; }
            else this.x = x;
            continue;
          }
          if (code === 0x0a || code === 0x0b || code === 0x0c) { this.pendingWrap = false; this.newline(); i++; continue; }
          if (code === 0x0d) { this.x = 0; this.pendingWrap = false; i++; continue; }
          if (code === 0x1b) { this.state = "esc"; i++; continue; }
        }
        const cp = str.codePointAt(i);
        const stepLen = cp > 0xffff ? 2 : 1;
        this.step(stepLen === 2 ? str.slice(i, i + 2) : str[i]);
        i += stepLen;
      }
      this.version++;
    }
    step(ch) {
      const state = this.state;
      if (state === "esc") return this.escape(ch);
      if (state === "csi") {
        const c = ch.charCodeAt(0);
        if ((c >= 0x30 && c <= 0x3f) || (c >= 0x20 && c <= 0x2f) || c === 0x21) { this.params += ch; return; }
        this.state = "text";
        return this.csi(ch, this.params);
      }
      if (state === "osc") {
        if (ch === "\x07") { this.endOsc(); return; }
        if (ch === "\x1b") { this.state = "osc-esc"; return; }
        if (this.osc.length < 4000) this.osc += ch;
        return;
      }
      if (state === "osc-esc") { this.endOsc(); if (ch !== "\\") this.step(ch); return; }
      if (state === "charset") { this.state = "text"; return; }
      switch (ch) {
        case "\x1b": this.state = "esc"; return;
        case "\r": this.x = 0; this.pendingWrap = false; return;
        case "\n": case "\x0b": case "\x0c": this.pendingWrap = false; this.newline(); return;
        case "\b": if (this.x > 0) this.x--; this.pendingWrap = false; return;
        case "\t": this.x = Math.min(this.cols - 1, (Math.floor(this.x / 8) + 1) * 8); return;
        case "\x07": case "\x00": case "\x0e": case "\x0f": return;
        default:
          if (ch < " " || ch === "\x7f") return;
          this.put(ch);
      }
    }
    endOsc() {
      const sep = this.osc.indexOf(";");
      const code = sep === -1 ? this.osc : this.osc.slice(0, sep);
      if (code === "0" || code === "2") this.title = sep === -1 ? "" : this.osc.slice(sep + 1);
      this.osc = ""; this.state = "text";
    }
    escape(ch) {
      if (ch === "D" || ch === "E" || ch === "M") this.pendingWrap = false;
      this.state = "text";
      switch (ch) {
        case "[": this.state = "csi"; this.params = ""; return;
        case "]": this.state = "osc"; this.osc = ""; return;
        case "(": case ")": case "*": case "+": this.state = "charset"; return;
        case "7": this.saved = { x: this.x, y: this.y, attr: this.attr }; return;
        case "8": ({ x: this.x, y: this.y, attr: this.attr } = this.saved); this.pendingWrap = false; return;
        case "D": this.newline(); return;
        case "E": this.x = 0; this.newline(); return;
        case "M": if (this.y === this.top) this.scrollDown(); else if (this.y > 0) this.y--; return;
        case "c": this.reset(); return;
        default:
      }
    }
    // If an edit cuts a two-column glyph, neither half can stand on its own.
    splitWide(line, at) {
      if (at > 0 && line[at]?.ch === "") {
        line[at - 1] = blank(this.bgOnly());
        line[at] = blank(this.bgOnly());
      }
    }
    clear(line, from, to) {
      this.trim(line);
      this.splitWide(line, from);
      this.splitWide(line, to);
      const bg = this.bgOnly();
      for (let i = from; i < to; i++) {
        const cell = line[i];
        cell.ch = " ";
        cell.attr = bg;
      }
      line._rev = (line._rev || 0) + 1;
    }
    csi(final, raw) {
      const priv = raw.length > 0 && raw.charCodeAt(0) === 63; // '?'
      let start = 0;
      if (raw.length > 0) {
        const c0 = raw.charCodeAt(0);
        if (c0 === 63 || c0 === 62 || c0 === 61 || c0 === 33) start = 1; // ? > = !
      }
      const args = [];
      let val = 0, hasNum = false;
      for (let i = start; i <= raw.length; i++) {
        const c = i < raw.length ? raw.charCodeAt(i) : 59; // ';'
        if (c >= 48 && c <= 57) { val = val * 10 + (c - 48); hasNum = true; }
        else if (c === 59) { args.push(hasNum ? val : NaN); val = 0; hasNum = false; }
      }
      const n = (i = 0, d = 1) => (Number.isFinite(args[i]) && args[i] > 0 ? args[i] : d);
      const line = this.lines[this.y];
      if (final === "P" || final === "@") {
        const count = Math.min(n(), this.cols - this.x);
        this.trim(line);
        this.splitWide(line, this.x);
        this.splitWide(line, final === "P" ? this.x + count : this.cols - count);
      }
      // Styling, status queries and input or cursor visibility flags don't move the cursor off the margin.
      const flags = priv && (final === "h" || final === "l") && args.every(m => m === 1 || m === 25 || m === 2004);
      if (final !== "m" && final !== "n" && final !== "c" && !flags) this.pendingWrap = false;
      switch (final) {
        case "A": this.y = Math.max(this.y < this.top ? 0 : this.top, this.y - n()); break;
        case "B": case "e": this.y = Math.min(this.y > this.bottom ? this.rows - 1 : this.bottom, this.y + n()); break;
        case "C": case "a": this.x = Math.min(this.cols - 1, this.x + n()); break;
        case "D": this.x = Math.max(0, this.x - n()); break;
        case "E": this.x = 0; this.y = Math.min(this.rows - 1, this.y + n()); break;
        case "F": this.x = 0; this.y = Math.max(0, this.y - n()); break;
        case "G": case "`": this.x = Math.min(this.cols - 1, n() - 1); break;
        case "d": this.y = Math.min(this.rows - 1, n() - 1); break;
        case "H": case "f": this.y = Math.min(this.rows - 1, n(0) - 1); this.x = Math.min(this.cols - 1,
          n(1) - 1); break;
        case "J": {
          const mode = args[0] || 0;
          if (mode === 0) { this.clear(line, this.x,
            this.cols); for (let r = this.y + 1; r < this.rows; r++) this.clear(this.lines[r], 0, this.cols); }
          else if (mode === 1) { this.clear(line, 0,
            this.x + 1); for (let r = 0; r < this.y; r++) this.clear(this.lines[r], 0, this.cols); }
          else if (mode === 2 || mode === 3) {
            for (let r = 0; r < this.rows; r++) this.clear(this.lines[r], 0, this.cols);
            if (mode === 3) this._sbClear();
          }
          break;
        }
        case "K": {
          const mode = args[0] || 0;
          if (mode === 0) this.clear(line, this.x, this.cols);
          else if (mode === 1) this.clear(line, 0, this.x + 1);
          else this.clear(line, 0, this.cols);
          break;
        }
        case "L": if (this.y >= this.top && this.y <= this.bottom) this.scrollDown(n(), this.y, this.bottom); break;
        case "M": if (this.y >= this.top && this.y <= this.bottom) this.scrollUp(n(), this.y, this.bottom); break;
        case "P": line.splice(this.x, Math.min(n(), this.cols - this.x));
          while (line.length < this.cols) line.push(blank(this.bgOnly()));
          line._rev = (line._rev || 0) + 1; break;
        case "@":
          for (let i = 0; i < Math.min(n(), this.cols - this.x); i++) line.splice(this.x, 0, blank(this.bgOnly()));
          line.length = this.cols; line._rev = (line._rev || 0) + 1; break;
        case "X": this.clear(line, this.x, Math.min(this.cols, this.x + n())); break;
        case "S": this.scrollUp(n()); break;
        case "T": this.scrollDown(n()); break;
        case "r": {
          const top = n(0) - 1, bottom = (Number.isFinite(args[1]) && args[1] > 0 ? args[1] : this.rows) - 1;
          if (top < bottom && bottom < this.rows) { this.top = top; this.bottom = bottom; this.x = 0; this.y = 0; }
          break;
        }
        case "s": this.saved = { x: this.x, y: this.y, attr: this.attr }; break;
        case "u": ({ x: this.x, y: this.y, attr: this.attr } = this.saved); break;
        case "m":
          if (raw === "" || (args.length === 1 && (!Number.isFinite(args[0]) || args[0] === 0))) this.attr = PLAIN;
          else this.sgr(args);
          break;
        case "n": if (args[0] === 6) this.respond(`\x1b[${this.y + 1};${this.x + 1}R`);
          else if (args[0] === 5) this.respond("\x1b[0n"); break;
        case "c": if (!raw.startsWith(">")) this.respond("\x1b[?1;2c"); break;
        case "h": case "l": if (priv) this.mode(args, final === "h"); break;
        default:
      }
    }
    mode(args, on) {
      for (const m of args) {
        if (m === 25) this.cursorVisible = on;
        else if (m === 1) this.appCursor = on;
        else if (m === 2004) this.bracketedPaste = on;
        else if (m === 1049 || m === 1047 || m === 47) {
          if (on && !this.alt) {
            if (m === 1049) this.saved = { x: this.x, y: this.y, attr: this.attr };
            // each screen has its own saved cursor: what the program saves must not replace the shell's
            this.mainSaved = this.saved; this.saved = { x: 0, y: 0, attr: PLAIN };
            this.alt = this.grid(this.rows); this.lines = this.alt;
            this.top = 0; this.bottom = this.rows - 1;
          } else if (!on && this.alt) {
            this.alt = null; this.lines = this.main;
            this.saved = this.mainSaved; this.mainSaved = null;
            this.top = 0; this.bottom = this.rows - 1;
            if (m === 1049) ({ x: this.x, y: this.y, attr: this.attr } = this.saved);
          }
        }
      }
    }
    sgr(args) {
      const a = { ...this.attr };
      for (let i = 0; i < args.length; i++) {
        const v = Number.isFinite(args[i]) ? args[i] : 0;
        if (v === 0) Object.assign(a, PLAIN);
        else if (v === 1) a.bold = true;
        else if (v === 2) a.dim = true;
        else if (v === 3) a.italic = true;
        else if (v === 4) a.underline = true;
        else if (v === 7) a.inverse = true;
        else if (v === 22) { a.bold = false; a.dim = false; }
        else if (v === 23) a.italic = false;
        else if (v === 24) a.underline = false;
        else if (v === 27) a.inverse = false;
        else if (v >= 30 && v <= 37) a.fg = palette(v - 30);
        else if (v >= 90 && v <= 97) a.fg = palette(v - 90 + 8);
        else if (v === 39) a.fg = null;
        else if (v >= 40 && v <= 47) a.bg = palette(v - 40);
        else if (v >= 100 && v <= 107) a.bg = palette(v - 100 + 8);
        else if (v === 49) a.bg = null;
        else if (v === 38 || v === 48) {
          const key = v === 38 ? "fg" : "bg";
          if (args[i + 1] === 5 && Number.isFinite(args[i + 2])) { a[key] = palette(args[i + 2] & 255); i += 2; }
          else if (args[i + 1] === 2) {
            const [r, g, b] = [args[i + 2], args[i + 3], args[i + 4]].map((c) => (Number.isFinite(c) ? c & 255 : 0));
            a[key] = `rgb(${r},${g},${b})`; i += 4;
          }
        }
      }
      this.attr = internAttr(a);
    }
    // the visible text, for tests and for copying the screen
    text(withScrollback = false) {
      const rows = withScrollback && this.lines === this.main ? [...this.scrollback, ...this.lines] : this.lines;
      return rows.map((line) => this.visible(line).map((c) => c.ch).join("").trimEnd()).join("\n").trimEnd();
    }
    // A wide glyph has one node, even with the cursor on its continuation cell.
    visibleRuns(line, cursorCol) {
      const cells = this.visible(line);
      return this.rowRuns(cells, cells[cursorCol]?.ch === "" ? cursorCol - 1 : cursorCol);
    }
    // the screen as HTML-free rows of runs: [{text, style}] per line, the cursor marked
    rowRuns(line, cursorCol) {
      const len = line.length;
      if (cursorCol < 0) {
        let plain = true;
        for (let c = 0; c < len; c++) {
          if (line[c].attr !== PLAIN) { plain = false; break; }
        }
        if (plain) {
          let text = "";
          for (let c = 0; c < len; c++) {
            const ch = line[c].ch;
            if (ch !== "") text += ch;
          }
          return text ? [{ text, style: "", cursor: false }] : [];
        }
      }
      const out = [];
      let prevAttr = null;
      let prevStyle = "";
      let curText = "";
      let curStyle = "";
      let curCursor = false;
      let hasCur = false;
      for (let c = 0; c < len; c++) {
        const cell = line[c];
        if (cell.ch === "") continue;
        const cursor = c === cursorCol;
        let style;
        if (!cursor && cell.attr === prevAttr) style = prevStyle;
        else {
          style = styleOf(cell.attr, cursor);
          if (!cursor) { prevAttr = cell.attr; prevStyle = style; }
        }
        if (hasCur && curStyle === style && !cursor && !curCursor) {
          curText += cell.ch;
        } else {
          if (hasCur) out.push({ text: curText, style: curStyle, cursor: curCursor });
          curText = cell.ch; curStyle = style; curCursor = cursor; hasCur = true;
        }
      }
      if (hasCur) out.push({ text: curText, style: curStyle, cursor: curCursor });
      return out;
    }
    runs(withScrollback = true) {
      const lines = withScrollback && this.lines === this.main ? [...this.scrollback, ...this.lines] : this.lines;
      const offset = lines.length - this.rows;
      return lines.map((line, r) => this.visibleRuns(line, this.cursorVisible && r - offset === this.y ? this.x : -1));
    }
  }

  const STYLE_CACHE = [new WeakMap(), new WeakMap()];
  function styleOf(a, cursor) {
    const cache = STYLE_CACHE[cursor ? 1 : 0];
    const hit = cache.get(a);
    if (hit !== undefined) return hit;
    let fg = a.fg, bg = a.bg;
    if (a.inverse !== cursor) { const f = fg; fg = bg || "var(--term-bg)"; bg = f || "var(--term-fg)"; }
    const parts = [];
    if (fg) parts.push(`color:${fg}`);
    if (bg) parts.push(`background:${bg}`);
    if (a.bold) parts.push("font-weight:700");
    if (a.dim) parts.push("opacity:.65");
    if (a.italic) parts.push("font-style:italic");
    if (a.underline) parts.push("text-decoration:underline");
    const css = parts.join(";");
    cache.set(a, css);
    return css;
  }

  // Keys as a terminal sends them.
  function keyInput(event, screen) {
    if (event.metaKey || event.isComposing) return "";
    const app = screen && screen.appCursor;
    const arrows = { ArrowUp: "A", ArrowDown: "B", ArrowRight: "C", ArrowLeft: "D", Home: "H", End: "F" };
    const keys = { Enter: "\r", Backspace: "\x7f", Tab: event.shiftKey ? "\x1b[Z" : "\t", Escape: "\x1b",
      Delete: "\x1b[3~", PageUp: "\x1b[5~", PageDown: "\x1b[6~", Insert: "\x1b[2~",
      F1: "\x1bOP", F2: "\x1bOQ", F3: "\x1bOR", F4: "\x1bOS", F5: "\x1b[15~", F6: "\x1b[17~", F7: "\x1b[18~",
      F8: "\x1b[19~", F9: "\x1b[20~", F10: "\x1b[21~", F11: "\x1b[23~", F12: "\x1b[24~" };
    let value = arrows[event.key] ? (app ? "\x1bO" : "\x1b[") + arrows[event.key]
      : keys[event.key] || (event.key.length === 1 || /^\p{L}$/u.test(event.key) ? event.key : "");
    if (event.ctrlKey && !event.altKey) {
      const k = event.key;
      if (/^[a-z]$/i.test(k)) value = String.fromCharCode(k.toUpperCase().charCodeAt(0) - 64);
      else if (k === " " || k === "@") value = "\x00";
      else if (k === "[") value = "\x1b";
      else if (k === "\\") value = "\x1c";
      else if (k === "]") value = "\x1d";
      else if (k === "/" || k === "_") value = "\x1f";
    }
    if (event.altKey && value && !event.ctrlKey) value = "\x1b" + value;
    return value;
  }

  // Draws a Screen into an element: one div per line, spans per run of the same look. Only lines that changed are
  // written again, and scrollback eviction shifts head DOM nodes instead of rewriting the whole buffer.
  function render(screen, node) {
    const atEnd = node.scrollHeight - node.scrollTop - node.clientHeight < 30;
    const useScroll = screen.lines === screen.main && screen._sbLen > 0;
    const sbLen = useScroll ? screen._sbLen : 0;
    const total = sbLen + screen.lines.length;
    const lineAt = (i) => (i < sbLen ? screen._sbAt(i) : screen.lines[i - sbLen]);
    const firstId = total > 0 ? lineAt(0)._id : 0;
    let rows = node._rowNodes;
    let synced = Boolean(rows && rows.length === node.childElementCount);
    if (!synced) rows = node._rowNodes = Array.from(node.children);
    const prevSbLen = node._lastSbLen || 0;
    let sbChanged = prevSbLen !== sbLen || node._lastSbRev !== screen._sbRev || node._lastFirstId !== firstId
      || node._lastUseScroll !== useScroll;
    let fullScan = !synced || node._lastUseScroll !== useScroll || node._lastCols !== screen.cols
      || node._lastRows !== screen.rows || node._lastSbClearRev !== screen._sbClearRev;
    let drop = 0;
    if (firstId && rows.length > 0 && rows[0]._rowId !== firstId) {
      while (drop < rows.length && rows[drop]._rowId !== firstId) drop++;
      if (drop < rows.length) {
        if (drop === 1 && typeof rows[0].remove === "function") {
          rows[0].remove();
          rows.shift();
        } else {
          const range = document.createRange();
          range.setStartBefore(rows[0]);
          range.setEndAfter(rows[drop - 1]);
          range.deleteContents();
          rows.splice(0, drop);
        }
      } else {
        fullScan = true;
      }
      sbChanged = true;
    }
    if (rows.length > total) {
      const range = document.createRange();
      range.setStartBefore(rows[total]);
      range.setEndAfter(rows[rows.length - 1]);
      range.deleteContents();
      rows.length = total;
      sbChanged = true;
    } else if (rows.length < total) {
      const frag = document.createDocumentFragment();
      for (let k = rows.length; k < total; k++) {
        const div = document.createElement("div");
        rows.push(div);
        frag.append(div);
      }
      node.append(frag);
      sbChanged = true;
    }
    const offset = total - screen.rows;
    let start;
    if (!sbChanged && !fullScan) {
      start = Math.max(0, offset);
    } else if (!fullScan && prevSbLen > 0 && sbLen > 0) {
      const kept = Math.min(Math.max(0, prevSbLen - drop), sbLen);
      start = kept > 0 && rows[0]._rowId === firstId && rows[kept - 1]._rowId === lineAt(kept - 1)._id ? kept : 0;
    } else {
      start = 0;
    }
    let mutated = sbChanged;
    for (let i = start; i < total; i++) {
      const line = lineAt(i);
      const cursorCol = screen.cursorVisible && i - offset === screen.y ? screen.x : -1;
      const div = rows[i];
      if (div._rowId === line._id && div._rowRev === line._rev && div._cursorCol === cursorCol) continue;
      mutated = true;
      div._rowId = line._id;
      div._rowRev = line._rev;
      div._cursorCol = cursorCol;
      const runs = screen.visibleRuns(line, cursorCol);
      if (!runs.length) {
        div.replaceChildren(document.createTextNode(" "));
        continue;
      }
      if (runs.length === 1 && !runs[0].style && !runs[0].cursor) {
        div.textContent = runs[0].text;
        continue;
      }
      const nodes = new Array(runs.length);
      for (let r = 0; r < runs.length; r++) {
        const run = runs[r];
        if (!run.style && !run.cursor) { nodes[r] = document.createTextNode(run.text); continue; }
        const span = document.createElement("span");
        span.textContent = run.text;
        if (run.style) span.style.cssText = run.style;
        if (run.cursor) span.className = "cursor";
        nodes[r] = span;
      }
      div.replaceChildren(...nodes);
    }
    node._lastSbLen = sbLen;
    node._lastSbRev = screen._sbRev;
    node._lastFirstId = firstId;
    node._lastUseScroll = useScroll;
    node._lastCols = screen.cols;
    node._lastRows = screen.rows;
    node._lastSbClearRev = screen._sbClearRev;
    if (atEnd && mutated) node.scrollTop = node.scrollHeight;
  }

  const api = { Screen, keyInput, render, wide };
  if (typeof module !== "undefined") module.exports = api;
  else globalThis.FreehandTerminal = api;
})();
