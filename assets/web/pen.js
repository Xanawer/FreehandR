/* A filled outline written as one pen stroke, for the opening animation (splash.js) and the welcome page
   (welcome-motion.js). An outline that is one stroke runs out along one edge from the tail to the tip and back along
   the other; pairing the two edges point by point gives the stroke in order, so it can grow along itself.
   freehandPen(path) takes a path element holding one closed outline and returns { length, at(k) }: at(k) is the path
   data of the stroke written to the fraction k, with a round nib at its leading edge. */
(function pen() {
  "use strict";
  const made = new Map();  // the same outline drawn again (each new welcome page) is not worked out again

  /* The outline's points, *step* apart along it. Worked out here from the path data, which takes a few milliseconds:
     the browser's getPointAtLength, asked once per point, takes the better part of a second for the logo. Absolute
     M, L, Q, C and Z are what the drawings use; anything else is left to the browser. */
  function outline(d, step) {
    const tokens = d.match(/[A-Za-z]|-?(?:\d+\.?\d*|\.\d+)(?:e-?\d+)?/g) || [];
    const fine = [];  // the outline as short straight pieces
    let at = 0, cmd = "", x = 0, y = 0, x0 = 0, y0 = 0;
    const num = () => +tokens[at++];
    while (at < tokens.length) {
      const tok = tokens[at];
      const cc = tok.charCodeAt(0);
      if ((cc >= 65 && cc <= 90) || (cc >= 97 && cc <= 122)) cmd = tokens[at++];
      if (cmd === "M") {
        if (fine.length) return null;  // one outline only
        x = x0 = num(); y = y0 = num(); fine.push([x, y]); cmd = "L";
      } else if (cmd === "L") { x = num(); y = num(); fine.push([x, y]); }
      else if (cmd === "Q") {
        const cx = num(), cy = num(), ex = num(), ey = num();
        for (let i = 1; i <= 16; i++) {  // direct quadratic Bernstein evaluation, sixteen pieces a curve
          const t = i / 16, u = 1 - t, uu = u * u, ut2 = 2 * u * t, tt = t * t;
          fine.push([uu * x + ut2 * cx + tt * ex, uu * y + ut2 * cy + tt * ey]);
        }
        x = ex; y = ey;
      } else if (cmd === "C") {
        const c1x = num(), c1y = num(), c2x = num(), c2y = num(), ex = num(), ey = num();
        for (let i = 1; i <= 16; i++) {  // direct cubic Bernstein evaluation, sixteen pieces a curve
          const t = i / 16, u = 1 - t, u2 = u * u, t2 = t * t;
          const b0 = u2 * u, b1 = 3 * u2 * t, b2 = 3 * u * t2, b3 = t2 * t;
          fine.push([b0 * x + b1 * c1x + b2 * c2x + b3 * ex, b0 * y + b1 * c1y + b2 * c2y + b3 * ey]);
        }
        x = ex; y = ey;
      } else if (cmd === "Z" || cmd === "z") { fine.push([x0, y0]); x = x0; y = y0; cmd = ""; }
      else return null;
    }
    if (fine.length < 3) return null;
    const fineLen = fine.length;
    const lens = new Float64Array(fineLen);
    for (let i = 1; i < fineLen; i++) {
      const dx = fine[i][0] - fine[i - 1][0], dy = fine[i][1] - fine[i - 1][1];
      lens[i] = lens[i - 1] + Math.sqrt(dx * dx + dy * dy);
    }
    const L = lens[fineLen - 1], N = Math.max(8, Math.ceil(L / step)), P = new Array(N);
    for (let i = 0, j = 1; i < N; i++) {
      const want = i * L / N;
      while (j < fineLen - 1 && lens[j] < want) j++;
      const k = (want - lens[j - 1]) / (lens[j] - lens[j - 1] || 1);
      P[i] = [lerp(fine[j - 1][0], fine[j][0], k), lerp(fine[j - 1][1], fine[j][1], k)];
    }
    return P;
  }
  const lerp = (a, b, k) => a + (b - a) * k;
  function slowly(path, step) {
    const L = path.getTotalLength(), N = Math.max(8, Math.ceil(L / step)), P = [];
    for (let i = 0; i < N; i++) { const q = path.getPointAtLength(i * L / N); P.push([q.x, q.y]); }
    return P;
  }

  // Run DTW restricted to per-row windows [lo[i], hi[i]]; returns null if the path touches a non-boundary edge.
  function runWindowedDtw(ax, ay, bx, by, n, m, lo, hi, allowEdge) {
    const sqrt = Math.sqrt, fround = Math.fround;
    let maxW = 0;
    for (let i = 0; i < n; i++) {
      const w = hi[i] - lo[i] + 1;
      if (w > maxW) maxW = w;
    }
    const dir = new Uint8Array(n * maxW);
    let prev = new Float32Array(m + 2);
    let cur = new Float32Array(m + 2);
    prev.fill(Infinity);
    prev[0] = 0;
    for (let i = 0; i < n; i++) {
      const jLo = lo[i], jHi = hi[i];
      const rowOff = i * maxW - jLo;
      const xi = ax[i], yi = ay[i];
      cur[jLo] = Infinity;
      let left = Infinity;
      for (let j = jLo; j <= jHi; j++) {
        const a = prev[j + 1];
        const diag = prev[j];
        let best, step;
        if (diag <= a && diag <= left) { best = diag; step = 0; }
        else if (a <= left) { best = a; step = 1; }
        else { best = left; step = 2; }
        const dx = xi - bx[j], dy = yi - by[j];
        left = fround(sqrt(dx * dx + dy * dy) + best);
        cur[j + 1] = left;
        dir[rowOff + j] = step;
      }
      cur[jHi + 2] = Infinity;
      if (i === 0) prev[0] = Infinity;
      for (let j = jLo + 1; j <= jHi + 1; j++) prev[j] = Infinity;
      const tmp = prev; prev = cur; cur = tmp;
    }
    const stepsI = [], stepsJ = [];
    for (let i = n - 1, j = m - 1; ;) {
      stepsI.push(i); stepsJ.push(j);
      if (!i && !j) break;
      const jLo = lo[i], jHi = hi[i];
      if (!allowEdge && ((j === jLo && jLo > 0) || (j === jHi && jHi < m - 1))) return null;
      const step = dir[i * maxW + j - jLo];
      if (step === 0) { i--; j--; }
      else if (step === 1) i--;
      else j--;
    }
    stepsI.reverse(); stepsJ.reverse();
    return { stepsI, stepsJ };
  }

  // Pair two outline edges via coarse-to-fine banded DTW, widening automatically if any edge is touched.
  function pairEdges(ax, ay, bx, by, n, m) {
    if (n >= 200 && m >= 200) {
      const stride = 4;
      const nc = Math.floor((n - 1) / stride) + 1, mc = Math.floor((m - 1) / stride) + 1;
      const cax = new Float64Array(nc), cay = new Float64Array(nc);
      const cbx = new Float64Array(mc), cby = new Float64Array(mc);
      for (let i = 0; i < nc; i++) { const k = Math.min(i * stride, n - 1); cax[i] = ax[k]; cay[i] = ay[k]; }
      for (let j = 0; j < mc; j++) { const k = Math.min(j * stride, m - 1); cbx[j] = bx[k]; cby[j] = by[k]; }
      cax[nc - 1] = ax[n - 1]; cay[nc - 1] = ay[n - 1];
      cbx[mc - 1] = bx[m - 1]; cby[mc - 1] = by[m - 1];
      const coarse = pairEdges(cax, cay, cbx, cby, nc, mc);
      const lo = new Int32Array(n), hi = new Int32Array(n);
      for (let radius = 24; radius <= 128; radius *= 2) {
        lo.fill(m); hi.fill(-1);
        for (let s = 0; s < coarse.stepsI.length; s++) {
          const i0 = Math.min(coarse.stepsI[s] * stride, n - 1);
          const i1 = Math.min(i0 + stride, n - 1);
          const jMid = Math.min(coarse.stepsJ[s] * stride, m - 1);
          const jLo = jMid > radius ? jMid - radius : 0;
          const jHi = jMid + radius < m ? jMid + radius : m - 1;
          for (let i = i0; i <= i1; i++) {
            if (jLo < lo[i]) lo[i] = jLo;
            if (jHi > hi[i]) hi[i] = jHi;
          }
        }
        lo[0] = 0; hi[n - 1] = m - 1;
        const fine = runWindowedDtw(ax, ay, bx, by, n, m, lo, hi, false);
        if (fine) return fine;
      }
    }
    const lo = new Int32Array(n), hi = new Int32Array(n);
    const scale = n > 1 ? (m - 1) / (n - 1) : 0;
    for (let band = Math.max(32, Math.abs(n - m) + Math.ceil(Math.max(n, m) * 0.16)); ; band *= 2) {
      const full = band * 2 + 1 >= m;
      for (let i = 0; i < n; i++) {
        if (full) { lo[i] = 0; hi[i] = m - 1; }
        else {
          const c = Math.round(i * scale);
          lo[i] = c > band ? c - band : 0;
          hi[i] = c + band < m ? c + band : m - 1;
        }
      }
      const res = runWindowedDtw(ax, ay, bx, by, n, m, lo, hi, full);
      if (res) return res;
    }
  }

  // the points of an outline, for whoever needs its size or its turn without a pen (null: ask the browser)
  window.freehandOutline = outline;

  window.freehandPen = function freehandPen(path, step = .5) {
    const whole = path.getAttribute("d"), key = step + " " + whole;
    if (made.has(key)) return made.get(key);
    const P = outline(whole, step) || slowly(path, step), N = P.length;
    let iS = 0, iE = 0;  // the two caps: the leftmost and the rightmost point of the outline
    for (let i = 1; i < N; i++) {
      if (P[i][0] < P[iS][0]) iS = i;
      if (P[i][0] > P[iE][0]) iE = i;
    }
    const A = [], B = [];
    for (let i = iS; ; i = (i + 1) % N) { A.push(P[i]); if (i === iE) break; }
    for (let i = iS; ; i = (i - 1 + N) % N) { B.push(P[i]); if (i === iE) break; }
    const n = A.length, m = B.length;
    const ax = new Float64Array(n), ay = new Float64Array(n);
    const bx = new Float64Array(m), by = new Float64Array(m);
    for (let i = 0; i < n; i++) { ax[i] = A[i][0]; ay[i] = A[i][1]; }
    for (let j = 0; j < m; j++) { bx[j] = B[j][0]; by[j] = B[j][1]; }
    const { stepsI, stepsJ } = pairEdges(ax, ay, bx, by, n, m);
    const stepCount = stepsI.length;
    const cum = new Float64Array(stepCount);
    let turn = 0;
    for (let s = 1; s < stepCount; s++) {
      const i0 = stepsI[s - 1], j0 = stepsJ[s - 1], i1 = stepsI[s], j1 = stepsJ[s];
      const dx = ax[i1] + bx[j1] - ax[i0] - bx[j0], dy = ay[i1] + by[j1] - ay[i0] - by[j0];
      cum[s] = cum[s - 1] + Math.sqrt(dx * dx + dy * dy) / 2;
      const x0 = ax[i0], y0 = ay[i0], x1 = ax[i1], y1 = ay[i1];
      const x2 = bx[j1], y2 = by[j1], x3 = bx[j0], y3 = by[j0];
      turn += (x0 * y1 - x1 * y0) + (x1 * y2 - x2 * y1) + (x2 * y3 - x3 * y2) + (x3 * y0 - x0 * y3);
    }
    const f = (v) => v.toFixed(2), str = (q) => f(q[0]) + " " + f(q[1]);
    const sa = A.map(str), sbr = B.map(str).reverse(), sweep = turn > 0 ? 1 : 0, total = cum[stepCount - 1];
    function at(k) {
      if (k >= 1) return whole;
      if (k <= 0) return "";
      const target = k * total;
      let lo = 0, hi = stepCount - 1;
      while (lo < hi) { const mid = (lo + hi) >> 1; if (cum[mid] < target) lo = mid + 1; else hi = mid; }
      const i = stepsI[lo], j = stepsJ[lo];
      const dx = ax[i] - bx[j], dy = ay[i] - by[j];
      const r = (Math.sqrt(dx * dx + dy * dy) / 2).toFixed(2);
      // the leading edge is a half circle from one edge to the other: a round nib
      return "M" + sa.slice(0, i + 1).join("L") + `A${r} ${r} 0 0 ${sweep} ` + sbr.slice(m - 1 - j).join("L") + "Z";
    }
    const made1 = { length: total, at };
    made.set(key, made1);
    return made1;
  };
})();
