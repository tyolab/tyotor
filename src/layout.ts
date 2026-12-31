/**
 * Terminator-style split tree, one per workspace (= Terminator tab).
 *   leaf  : a session pane
 *   split : children laid out side by side ("row", Terminator "split vertically")
 *           or stacked ("column", Terminator "split horizontally"), with size ratios.
 * The tree is plain JSON stored in the workspace, so the exact layout is restored.
 */

export type LNode =
  | { t: "leaf"; sid: string }
  | { t: "split"; dir: "row" | "column"; sizes: number[]; kids: LNode[] };

export const leaf = (sid: string): LNode => ({ t: "leaf", sid });

export function leaves(n?: LNode): string[] {
  if (!n) return [];
  return n.t === "leaf" ? [n.sid] : n.kids.flatMap(leaves);
}

/** Auto layout for sessions that have no saved tree (imports, first run): a near-square grid. */
export function gridOf(sids: string[]): LNode | undefined {
  if (!sids.length) return undefined;
  if (sids.length === 1) return leaf(sids[0]);
  const cols = Math.ceil(Math.sqrt(sids.length * 1.6));
  const rows: LNode[] = [];
  for (let i = 0; i < sids.length; i += cols) {
    const chunk = sids.slice(i, i + cols).map(leaf);
    rows.push(chunk.length === 1 ? chunk[0] : { t: "split", dir: "row", sizes: chunk.map(() => 1 / chunk.length), kids: chunk });
  }
  return rows.length === 1 ? rows[0] : { t: "split", dir: "column", sizes: rows.map(() => 1 / rows.length), kids: rows };
}

function normalize(n: LNode): LNode {
  if (n.t === "leaf") return n;
  // flatten same-direction nesting and drop single-child splits
  const kids: LNode[] = [], sizes: number[] = [];
  n.kids.forEach((k, i) => {
    const nk = normalize(k);
    if (nk.t === "split" && nk.dir === n.dir) {
      nk.kids.forEach((kk, j) => (kids.push(kk), sizes.push(n.sizes[i] * nk.sizes[j])));
    } else kids.push(nk), sizes.push(n.sizes[i] ?? 1 / n.kids.length);
  });
  if (kids.length === 1) return kids[0];
  const tot = sizes.reduce((a, b) => a + b, 0) || 1;
  return { ...n, kids, sizes: sizes.map((s) => s / tot) };
}

export function remove(n: LNode | undefined, sid: string): LNode | undefined {
  if (!n) return n;
  if (n.t === "leaf") return n.sid === sid ? undefined : n;
  const kept: LNode[] = [], sizes: number[] = [];
  n.kids.forEach((k, i) => {
    const r = remove(k, sid);
    if (r) kept.push(r), sizes.push(n.sizes[i]);
  });
  if (!kept.length) return undefined;
  return normalize({ ...n, kids: kept, sizes });
}

/** Split the pane `at`, putting `sid` after it, or before it with `before` (or append to root if `at` is absent). */
export function split(n: LNode | undefined, at: string | undefined, sid: string, dir: "row" | "column", before = false): LNode {
  if (!n) return leaf(sid);
  if (!at || !leaves(n).includes(at)) {
    return normalize({ t: "split", dir, sizes: [0.5, 0.5], kids: [n, leaf(sid)] });
  }
  const go = (x: LNode): LNode => {
    if (x.t === "leaf") return x.sid === at ? { t: "split", dir, sizes: [0.5, 0.5], kids: before ? [leaf(sid), x] : [x, leaf(sid)] } : x;
    return { ...x, kids: x.kids.map(go) };
  };
  return normalize(go(n));
}

/** Make the tree contain exactly `sids` (drop stale leaves, append new ones). */
export function reconcile(n: LNode | undefined, sids: string[]): LNode | undefined {
  let out = n;
  for (const s of leaves(n)) if (!sids.includes(s)) out = remove(out, s);
  const have = new Set(leaves(out));
  const missing = sids.filter((s) => !have.has(s));
  if (!out) return gridOf(missing);
  for (const s of missing) {
    const ls = leaves(out);
    out = split(out, ls[ls.length - 1], s, ls.length % 2 ? "row" : "column");
  }
  return out;
}

/** Path of split ancestors for a leaf: [node, childIndex][] */
function pathTo(n: LNode, sid: string, acc: [LNode & { t: "split" }, number][] = []): [LNode & { t: "split" }, number][] | null {
  if (n.t === "leaf") return n.sid === sid ? acc : null;
  for (let i = 0; i < n.kids.length; i++) {
    const r = pathTo(n.kids[i], sid, [...acc, [n, i]]);
    if (r) return r;
  }
  return null;
}

/** Ctrl+Shift+Arrow: grow/shrink the focused pane along `dir`. */
export function resize(n: LNode | undefined, sid: string, dir: "row" | "column", delta: number) {
  if (!n) return;
  const p = pathTo(n, sid);
  if (!p) return;
  for (let k = p.length - 1; k >= 0; k--) {
    const [sp, i] = p[k];
    if (sp.dir !== dir) continue;
    const j = i + (delta > 0 ? 1 : -1) < sp.kids.length && i + (delta > 0 ? 1 : -1) >= 0 ? i + (delta > 0 ? 1 : -1) : i - (delta > 0 ? 1 : -1);
    if (j < 0 || j >= sp.kids.length) return;
    const d = Math.abs(delta) * (j > i ? 1 : -1) * (delta > 0 ? 1 : -1);
    const a = sp.sizes[i] + d, b = sp.sizes[j] - d;
    if (a < 0.08 || b < 0.08) return;
    sp.sizes[i] = a;
    sp.sizes[j] = b;
    return;
  }
}

/** Swap two leaves (drag a pane header onto another pane). */
export function swap(n: LNode | undefined, a: string, b: string) {
  const go = (x: LNode) => {
    if (x.t === "leaf") x.sid = x.sid === a ? b : x.sid === b ? a : x.sid;
    else x.kids.forEach(go);
  };
  if (n) go(n);
}

/**
 * Render the tree into `host`. `paneOf(sid)` returns the existing pane element (we
 * move, never recreate, panes so terminals keep their state). Dividers are draggable.
 */
export function render(host: HTMLElement, n: LNode | undefined, paneOf: (sid: string) => HTMLElement | undefined, onChange: () => void) {
  const build = (x: LNode): HTMLElement => {
    if (x.t === "leaf") {
      const p = paneOf(x.sid);
      const slot = document.createElement("div");
      slot.className = "slot";
      if (p) slot.appendChild(p);
      return slot;
    }
    const box = document.createElement("div");
    box.className = `split ${x.dir}`;
    x.kids.forEach((k, i) => {
      const el = build(k);
      el.style.flex = `${x.sizes[i]} 1 0`;
      box.appendChild(el);
      if (i < x.kids.length - 1) {
        const div = document.createElement("div");
        div.className = `divider ${x.dir}`;
        div.addEventListener("mousedown", (e) => {
          e.preventDefault();
          const rect = box.getBoundingClientRect();
          const total = x.dir === "row" ? rect.width : rect.height;
          const start = x.dir === "row" ? e.clientX : e.clientY;
          const a0 = x.sizes[i], b0 = x.sizes[i + 1];
          const prev = el, next = () => div.nextElementSibling as HTMLElement;
          const mv = (m: MouseEvent) => {
            const d = ((x.dir === "row" ? m.clientX : m.clientY) - start) / total;
            const a = Math.max(0.05, Math.min(a0 + b0 - 0.05, a0 + d));
            x.sizes[i] = a;
            x.sizes[i + 1] = a0 + b0 - a;
            prev.style.flex = `${x.sizes[i]} 1 0`;
            next().style.flex = `${x.sizes[i + 1]} 1 0`;
          };
          const up = () => {
            removeEventListener("mousemove", mv);
            removeEventListener("mouseup", up);
            document.body.classList.remove("dragging");
            onChange();
          };
          document.body.classList.add("dragging");
          addEventListener("mousemove", mv);
          addEventListener("mouseup", up);
        });
        box.appendChild(div);
      }
    });
    return box;
  };
  host.replaceChildren(...(n ? [build(n)] : []));
}

/** Keep the tree's shape but put the leaves in a new order (tab reordering). */
export function permute(n: LNode | undefined, order: string[]): LNode | undefined {
  if (!n) return n;
  let i = 0;
  const go = (x: LNode): LNode => (x.t === "leaf" ? { t: "leaf", sid: order[i++] ?? x.sid } : { ...x, kids: x.kids.map(go) });
  return go(n);
}
