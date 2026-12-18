/**
 * What a shared conversation may carry: only the fields the share page draws.
 *
 * The chat holds far more on each message than it shows — raw module results (`toolResults`),
 * the model's reasoning (`thinkingText`, `reasoningTrace`, `finalReasoning`), library excerpts
 * (`libraryHits`), the arguments of every tool it ran. The share button sends the whole message,
 * and the share page hands its whole snapshot to the browser, so before this every one of those
 * fields sat in the page source of a public link while the screen showed none of them
 * (measured 2026-12-18 on a live share).
 *
 * This is an allow-list on purpose: a field added to messages later stays out until the share
 * page learns to draw it and it is named here. Applied where a share is written (both share
 * routes) and where it is served (the share page), so a snapshot stored before this shipped is
 * trimmed too.
 *
 * Keep it in step with app/share/[slug]/client.tsx — a field that page reads but this drops
 * shows as missing on the shared page, never as a leak.
 */

type Obj = Record<string, unknown>;

const isObj = (v: unknown): v is Obj => !!v && typeof v === 'object' && !Array.isArray(v);

function pick(src: Obj, keys: readonly string[]): Obj {
  const out: Obj = {};
  for (const k of keys) {
    if (src[k] !== undefined) out[k] = src[k];
  }
  return out;
}

const MESSAGE_KEYS = ['id', 'role', 'content', 'image', 'pickedSuggestion', 'suggestions', 'suggestionClick'] as const;
const BLOCK_KEYS = ['type', 'text', 'htmlContent', 'htmlHeight', 'name', 'props'] as const;
const FILE_KEYS = ['url', 'name', 'contentType'] as const;
// The approval card on the share page shows a one-line summary and, for a published page, a
// link — it reads these argument names and nothing else (shareSummary / ReadonlyPendingActions).
const PENDING_KEYS = ['planId', 'name', 'summary', 'status', 'errorMessage'] as const;
const PENDING_ARG_KEYS = ['slug', 'path', 'title', 'targetPath', 'jobId'] as const;

const SHOWN_ROLES = new Set(['user', 'system', 'assistant']);

function files(raw: unknown): Obj[] | undefined {
  if (!Array.isArray(raw)) return undefined;
  const out = raw.filter(isObj).map(f => pick(f, FILE_KEYS)).filter(f => typeof f.url === 'string');
  return out.length ? out : undefined;
}

function pendingActions(raw: unknown): Obj[] | undefined {
  if (!Array.isArray(raw)) return undefined;
  const out = raw.filter(isObj).map(p => {
    const kept = pick(p, PENDING_KEYS);
    if (isObj(p.args)) kept.args = pick(p.args, PENDING_ARG_KEYS);
    return kept;
  });
  return out.length ? out : undefined;
}

function shareMessage(raw: unknown): Obj | null {
  if (!isObj(raw)) return null;
  if (typeof raw.role !== 'string' || !SHOWN_ROLES.has(raw.role)) return null;
  const msg = pick(raw, MESSAGE_KEYS);
  const pending = pendingActions(raw.pendingActions);
  if (pending) msg.pendingActions = pending;
  const top = files(raw.producedFiles);
  if (top) msg.producedFiles = top;
  if (isObj(raw.data)) {
    const d = raw.data;
    const data: Obj = {};
    if (Array.isArray(d.blocks)) data.blocks = d.blocks.filter(isObj).map(b => pick(b, BLOCK_KEYS));
    if (isObj(d.buildSession)) data.buildSession = pick(d.buildSession, ['step', 'status']);
    const produced = files(d.producedFiles);
    if (produced) data.producedFiles = produced;
    if (Object.keys(data).length) msg.data = data;
  }
  return msg;
}

/** The snapshot a share keeps and serves. Messages the share page would not draw are dropped. */
export function shareSnapshot(messages: unknown): Obj[] {
  if (!Array.isArray(messages)) return [];
  const out: Obj[] = [];
  for (const m of messages) {
    const kept = shareMessage(m);
    if (kept) out.push(kept);
  }
  return out;
}
