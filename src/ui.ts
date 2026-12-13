/** Tiny DOM helpers — no framework on purpose. */

type Child = Node | string | false | null | undefined;

export function h(tag: string, attrs: Record<string, any> = {}, children: Child[] = []): HTMLElement {
  const el = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (v == null || v === false) continue;
    if (k.startsWith("on") && typeof v === "function") el.addEventListener(k.slice(2), v);
    else if (k === "checked" || k === "selected" || k === "value") (el as any)[k] = v;
    else el.setAttribute(k, v === true ? "" : String(v));
  }
  for (const c of children) if (c) el.append(c);
  return el;
}

export function modal(title: string, body: Child[], onOk: () => boolean | void | Promise<boolean | void>, okLabel = "OK") {
  const root = document.getElementById("modal-root")!;
  const close = () => wrap.remove();
  const ok = h("button", { class: "primary" }, [okLabel]);
  const wrap = h("div", { class: "modal-wrap" }, [
    h("div", { class: "modal" }, [
      h("h3", {}, [title]),
      h("div", { class: "modal-body" }, body),
      h("div", { class: "modal-foot" }, [h("button", { onclick: close }, ["Cancel"]), ok]),
    ]),
  ]);
  ok.addEventListener("click", async () => {
    if ((await onOk()) !== false) close();
  });
  wrap.addEventListener("keydown", (e) => {
    if (e.key === "Escape") close();
    if (e.key === "Enter" && (e.ctrlKey || (e.target as HTMLElement).tagName === "INPUT")) ok.click();
    e.stopPropagation();
  });
  root.appendChild(wrap);
  (wrap.querySelector("input:not([type=checkbox]),textarea,select") as HTMLElement | null)?.focus();
}

export function ask(title: string, hint = "", value = ""): Promise<string | null> {
  return new Promise((res) => {
    const inp = h("input", { value, placeholder: hint }) as HTMLInputElement;
    let done = false;
    modal(title, [hint ? h("p", { class: "hint" }, [hint]) : "", inp], () => {
      done = true;
      res(inp.value);
    });
    const obs = new MutationObserver(() => {
      if (!inp.isConnected) (obs.disconnect(), done || res(null));
    });
    obs.observe(document.getElementById("modal-root")!, { childList: true });
  });
}

export function toast(msg: string) {
  const t = h("div", { class: "toast" }, [msg]);
  document.body.appendChild(t);
  setTimeout(() => t.remove(), 4000);
}
