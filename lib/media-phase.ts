'use client';

import { useEffect, useRef, useState } from 'react';

// ── shared media generating-detection hook ──────────────────────────────────
// image_gen saves a grey placeholder PNG at the REAL url first (200 OK), so load success/failure
// cannot tell "generating" apart. The truth is the media record's status: ask the sibling
// <slug>.meta.json — poll while rendering, and on done attach a bytes version query (?v=) that
// also self-heals placeholders cached under the old immutable header. Media enters through
// several doors (image block / slideshow slide / markdown image / video card); detection behind
// one door leaves the others grey (measured 2026-08-09 — the markdown door did exactly that).
// Load failures (404 class) get backoff retries; when they run dry the phase is dead — never an
// eternal spinner.
//
// A place held for a file made somewhere else (a module's `_mediaPending`) says how long it is
// expected (`waitUntil`, epoch ms) and may be filled with another extension than the one its
// address guessed (a png where a webp was held) — on done the address follows the record.
export type MediaPhase = 'ok' | 'probe-wait' | 'meta-wait' | 'dead';

export const MEDIA_RETRY_DELAYS_S = [2, 3, 5, 8, 13, 21, 30, 30, 30, 30, 30, 30, 60, 60, 60, 60]; // ≈7.5분 — 생성 타임아웃(420s) 커버

const MEDIA_SRC_RE = /^(\/user\/media\/[^/?#]+)\.(png|jpg|jpeg|webp|gif|mp4|m4v|mov)$/i;
/** No `waitUntil` on the record: image_gen's own budget (8 min of polling, 15 min to stale). */
const DEFAULT_POLL_MS = 8 * 60 * 1000;
const DEFAULT_STALE_MS = 15 * 60 * 1000;
/** Grace past a record's `waitUntil` before the place reads as failed. */
const WAIT_GRACE_MS = 60 * 1000;
/** Poll every 3s; a held place with a long `waitUntil` drops to every 10s after two minutes. */
const FAST_POLL_MS = 3000;
const SLOW_POLL_MS = 10000;
const FAST_WINDOW_MS = 2 * 60 * 1000;

export function useMediaPhase(src: string, skip: boolean) {
  const [retryTick, setRetryTick] = useState(0);
  const [phase, setPhase] = useState<MediaPhase>('ok');
  const [ver, setVer] = useState<string | null>(null);
  // The address the record says the file has now — differs from `src` only when the held
  // place was filled with another extension.
  const [liveSrc, setLiveSrc] = useState<string | null>(null);
  const attemptRef = useRef(0);
  const timerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const phaseRef = useRef(phase);
  // Meta answered 404 = the media record itself is gone — the file is never coming, so the
  // load-failure retries fail fast instead of spinning the full 7.5-minute budget.
  const metaMissingRef = useRef(false);
  phaseRef.current = phase;
  useEffect(() => () => { if (timerRef.current) clearTimeout(timerRef.current); }, []);
  useEffect(() => {
    if (skip) return;
    const m = MEDIA_SRC_RE.exec(src ?? '');
    if (!m) return;
    let stop = false;
    const metaUrl = `${m[1]}.meta.json`;
    const started = Date.now();
    const check = async () => {
      try {
        const r = await fetch(metaUrl, { cache: 'no-store' });
        if (!r.ok) {
          if (r.status === 404) metaMissingRef.current = true;
          return; // no meta — behave as a plain element (with the fast-fail budget above)
        }
        if (stop) return;
        const rec = await r.json();
        if (stop) return;
        const st = rec?.status;
        if (st === 'error') { setPhase('dead'); return; }
        if (!st || st === 'done') {
          const ext = typeof rec?.ext === 'string' ? rec.ext.toLowerCase() : '';
          setLiveSrc(ext && ext !== m[2].toLowerCase() ? `${m[1]}.${ext}` : null);
          setVer(String(rec?.bytes ?? rec?.createdAt ?? '1'));
          setPhase('ok');
          return;
        }
        // A generation that died before finalize leaves meta 'rendering' forever (measured
        // 2026-08-09: one long-dead image spun a generating card when pulled from the media store).
        // Past its expected time — the record's own `waitUntil`, else image_gen's budget — a
        // rendering reads as failed.
        const now = Date.now();
        const until = Number(rec?.waitUntil) || 0;
        const staleAt = until
          ? until + WAIT_GRACE_MS
          : (rec?.createdAt ? Number(rec.createdAt) + DEFAULT_STALE_MS : Infinity);
        if (now > staleAt) {
          setPhase('dead');
          return;
        }
        setPhase('meta-wait');
        const pollUntil = until ? until + WAIT_GRACE_MS : started + DEFAULT_POLL_MS;
        if (now < pollUntil) {
          // A long wait (a held place) slows down after the first minutes; image_gen keeps 3s.
          const slow = until && now - started >= FAST_WINDOW_MS;
          timerRef.current = setTimeout(check, slow ? SLOW_POLL_MS : FAST_POLL_MS);
        } else {
          setPhase('dead');
        }
      } catch { /* network noise — the element load path handles itself */ }
    };
    check();
    return () => { stop = true; };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [src, skip]);
  const onError = () => {
    if (phaseRef.current === 'meta-wait') return; // the meta poll owns this wait
    const n = attemptRef.current;
    const budget = metaMissingRef.current ? 2 : MEDIA_RETRY_DELAYS_S.length;
    if (n >= budget) { setPhase('dead'); return; }
    attemptRef.current = n + 1;
    setPhase('probe-wait');
    timerRef.current = setTimeout(() => setRetryTick(t => t + 1), MEDIA_RETRY_DELAYS_S[n] * 1000);
  };
  const onLoad = () => setPhase('ok');
  const base = liveSrc ?? src;
  const verSrc = ver ? `${base}${base.includes('?') ? '&' : '?'}v=${ver}` : base;
  // Cache buster — so a cached 404 cannot make the retries spin in place.
  const probeSrc = retryTick > 0 ? `${verSrc}${verSrc.includes('?') ? '&' : '?'}r=${retryTick}` : verSrc;
  return { phase, probeSrc, retryTick, onLoad, onError };
}
