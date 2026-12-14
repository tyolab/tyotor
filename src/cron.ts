/**
 * Minimal 5-field cron ("m h dom mon dow") evaluated in an IANA time zone.
 * Supports *, lists (a,b), ranges (a-b), steps (*\/n, a-b/n), dow 0-7 (0/7 = Sun).
 */

type Field = Set<number>;

function parseField(src: string, min: number, max: number): Field | null {
  const out = new Set<number>();
  for (const part of src.split(",")) {
    const [range, stepS] = part.split("/");
    const step = stepS ? parseInt(stepS, 10) : 1;
    if (!step || step < 1) return null;
    let lo: number, hi: number;
    if (range === "*") (lo = min), (hi = max);
    else if (range.includes("-")) [lo, hi] = range.split("-").map((x) => parseInt(x, 10));
    else (lo = parseInt(range, 10)), (hi = stepS ? max : lo);
    if (isNaN(lo) || isNaN(hi) || lo < min || hi > max || lo > hi) return null;
    for (let v = lo; v <= hi; v += step) out.add(v);
  }
  return out;
}

export interface Cron { m: Field; h: Field; dom: Field; mon: Field; dow: Field; domStar: boolean; dowStar: boolean }

export function parseCron(expr: string): Cron | null {
  const f = expr.trim().split(/\s+/);
  if (f.length !== 5) return null;
  const m = parseField(f[0], 0, 59), h = parseField(f[1], 0, 23), dom = parseField(f[2], 1, 31), mon = parseField(f[3], 1, 12);
  const dow = parseField(f[4], 0, 7);
  if (!m || !h || !dom || !mon || !dow) return null;
  if (dow.has(7)) dow.add(0);
  return { m, h, dom, mon, dow, domStar: f[2] === "*", dowStar: f[4] === "*" };
}

export interface ZonedTime { y: number; mo: number; d: number; h: number; mi: number; dow: number }

const fmtCache = new Map<string, Intl.DateTimeFormat>();
export function zoned(t: Date, tz?: string): ZonedTime {
  const key = tz || "local";
  let f = fmtCache.get(key);
  if (!f) {
    f = new Intl.DateTimeFormat("en-US", { timeZone: tz || undefined, hourCycle: "h23", year: "numeric", month: "numeric", day: "numeric", hour: "numeric", minute: "numeric", weekday: "short" });
    fmtCache.set(key, f);
  }
  const p = Object.fromEntries(f.formatToParts(t).map((x) => [x.type, x.value]));
  const dow = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"].indexOf(p.weekday);
  return { y: +p.year, mo: +p.month, d: +p.day, h: +p.hour % 24, mi: +p.minute, dow };
}

export function matches(c: Cron, z: ZonedTime): boolean {
  if (!c.m.has(z.mi) || !c.h.has(z.h) || !c.mon.has(z.mo)) return false;
  // classic cron: if both dom and dow are restricted, either may match
  const domOk = c.dom.has(z.d), dowOk = c.dow.has(z.dow);
  if (!c.domStar && !c.dowStar) return domOk || dowOk;
  return domOk && dowOk;
}

/** "2026-12-14 09:45" in the schedule's zone — identifies one firing */
export function minuteKey(z: ZonedTime): string {
  const p = (n: number) => String(n).padStart(2, "0");
  return `${z.y}-${p(z.mo)}-${p(z.d)} ${p(z.h)}:${p(z.mi)}`;
}

/** next firing time (searches up to ~8 days ahead, minute by minute) */
export function nextRun(c: Cron, tz: string | undefined, from = new Date()): Date | null {
  const t = new Date(Math.floor(from.getTime() / 60000) * 60000 + 60000);
  for (let i = 0; i < 8 * 24 * 60; i++, t.setTime(t.getTime() + 60000)) if (matches(c, zoned(t, tz))) return new Date(t);
  return null;
}

export const PRESETS: { label: string; cron: string; tz?: string }[] = [
  { label: "Weekdays 09:45 Sydney (ASX pre-market)", cron: "45 9 * * 1-5", tz: "Australia/Sydney" },
  { label: "Weekdays 16:15 Sydney (ASX after close)", cron: "15 16 * * 1-5", tz: "Australia/Sydney" },
  { label: "Weekdays 09:15 New York (US pre-market)", cron: "15 9 * * 1-5", tz: "America/New_York" },
  { label: "Every 30 minutes", cron: "*/30 * * * *" },
  { label: "Hourly", cron: "0 * * * *" },
  { label: "Daily 08:00 (local)", cron: "0 8 * * *" },
];
