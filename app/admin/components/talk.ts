// ── Talking with a module's partner (config `talk: {send, read, attach?, label?, icon?}`) ───────
// Some modules front someone who answers on their own time — an outside assistant woken by a
// ping, say. The owner talks with them in the chat window itself: no Firebat model in between, so
// nothing here runs tools. `send` takes {text, files?: [{url, name, contentType}]}; `read` returns
//   {messages: [{id, from: 'me'|'them', text, at, files?, status?, error?, to?,
//                attachments?: [{kind, slot?, status, url?, error?}]}], waiting}
// `to` (theirs) = the owner lines an answer answers. The owner may send line after line without
// waiting, so the chat does not draw the thread in time order (Q1 Q2 A1 A2): each answer sits
// under the last of its lines, and a line still open shows "answering" in that same spot, which
// the answer takes when it arrives.
// A file still being made already has a place in the media store; the module re-holds it
// (`_mediaPending`, idempotent) and the place comes back as data.pendingMedia [{slot, url}], so
// the chat shows that file's own card in its making state, as it does for any file being made.
// `attach` returns upload addresses (`_uploadSlots` → data.uploadUrls) for the files a message
// will carry; the module's `upload` declaration decides the types and the size. `icon` is a file in
// the module folder, handed to the screen as a data URL.
// `waiting` = something is still to come (an answer, or a file being made), and the thread is
// read often until it arrives. Message ids sort in time order, which is what unread uses.

import { apiPost } from '../../../lib/api-fetch';
import { THINKING_STATUS } from '../hooks/chat-manager';
import type { Message } from '../types';

export type TalkPartner = {
  module: string;
  send: string;
  read: string;
  label: unknown;
  attach?: string;
  /** The action that empties the thread, when the partner declares one. */
  clear?: string;
  accept?: string[];
  maxBytes?: number;
  /** The module's declared icon as a data URL — the chat's avatar for this partner. */
  icon?: string;
};

export type TalkFile = { url: string; name?: string; contentType?: string };
export type TalkAttachment = { kind: string; slot?: string; status: 'making' | 'done' | 'failed'; url?: string; contentType?: string; error?: string };
export type TalkMessage = {
  id: string;
  from: 'me' | 'them';
  text: string;
  at?: string;
  files?: TalkFile[];
  /** Theirs only: the owner lines this answers. */
  to?: string[];
  /** Mine only: where the partner is with it. */
  status?: 'waiting' | 'processing' | 'done' | 'failed';
  error?: string;
  attachments?: TalkAttachment[];
};
export type TalkThread = {
  messages: TalkMessage[];
  waiting: boolean;
  /** Held places of files still being made, by slot — what their cards point at. */
  places?: Record<string, TalkFile>;
};

/** The partner's name: a string, or {ko, en} picked by the screen language. */
export function talkLabel(p: TalkPartner, lang: string): string {
  const l = p.label;
  if (typeof l === 'string' && l.trim()) return l;
  if (l && typeof l === 'object') {
    const m = l as Record<string, unknown>;
    const v = m[lang] ?? m.ko ?? m.en;
    if (typeof v === 'string' && v.trim()) return v;
  }
  return p.module;
}

/** Empties the thread through the partner's own `clear` action. */
export async function clearTalk(p: TalkPartner): Promise<void> {
  if (!p.clear) throw new Error('no clear action');
  const res = await apiPost<{ success: boolean; error?: string }>(
    '/api/module/run',
    { module: p.module, data: { action: p.clear } },
    { category: 'talk' },
  );
  if (!res.success) throw new Error(res.error || 'clear failed');
}

export async function readTalk(p: TalkPartner): Promise<TalkThread> {
  const res = await apiPost<{
    success: boolean;
    data?: Partial<TalkThread> & { pendingMedia?: { slot?: string; url?: string; contentType?: string }[] };
    error?: string;
  }>(
    '/api/module/run',
    { module: p.module, data: { action: p.read } },
    { category: 'talk' },
  );
  if (!res.success) throw new Error(res.error || 'read failed');
  const places: Record<string, TalkFile> = {};
  for (const p of Array.isArray(res.data?.pendingMedia) ? res.data!.pendingMedia! : []) {
    if (p && typeof p.slot === 'string' && typeof p.url === 'string' && p.url) {
      places[p.slot] = { url: p.url, ...(p.contentType ? { contentType: p.contentType } : {}) };
    }
  }
  return {
    messages: Array.isArray(res.data?.messages) ? res.data!.messages as TalkMessage[] : [],
    waiting: !!res.data?.waiting,
    places,
  };
}

/** The newest message from the partner — what "seen" and "unread" compare. */
export function latestTheirs(messages: TalkMessage[]): string {
  for (let i = messages.length - 1; i >= 0; i--) if (messages[i].from === 'them') return messages[i].id;
  return '';
}

/** When the thread last moved, either side — the sidebar row's time. 0 = no message yet. */
export function newestAt(messages: TalkMessage[]): number {
  let at = 0;
  for (const m of messages) {
    const t = m.at ? Date.parse(m.at) : NaN;
    if (Number.isFinite(t) && t > at) at = t;
  }
  return at;
}

const SEEN_KEY = 'firebat_talk_seen';
export function talkSeen(): Record<string, string> {
  try { return JSON.parse(localStorage.getItem(SEEN_KEY) || '{}') ?? {}; } catch { return {}; }
}
export function markTalkSeen(module: string, id: string) {
  if (!id) return;
  const seen = talkSeen();
  if ((seen[module] ?? '') >= id) return;
  seen[module] = id;
  try { localStorage.setItem(SEEN_KEY, JSON.stringify(seen)); } catch { /* private mode — unread just stays */ }
}

const isPicture = (f: TalkFile) =>
  (f.contentType ?? '').startsWith('image/') || /\.(png|jpe?g|gif|webp)(?:[?#]|$)/i.test(f.url);

/** The thread as chat messages, so the chat window draws it the way it draws any conversation:
 *  the owner's lines are user turns, the partner's are answers. Each answer is placed under the
 *  last line it answers; one that names no line still in view keeps its place in time. A line
 *  still open ends in its own thinking row, a line the partner gave up on in an error row, and a
 *  file being made with no held place yet in a row under the answer that carries it. */
export function talkToMessages(
  thread: TalkThread,
  words: { notAnswered: string; failed: string; making: (kind: string) => string },
): Message[] {
  const msgs = thread.messages;
  const at = new Map<string, number>();
  msgs.forEach((m, i) => { if (m.from === 'me') at.set(m.id, i); });
  const under = new Map<string, TalkMessage[]>();
  const anchored = new Set<string>();
  for (const m of msgs) {
    if (m.from !== 'them' || !Array.isArray(m.to)) continue;
    let anchor = -1;
    for (const id of m.to) {
      const i = at.get(id);
      if (i !== undefined && i > anchor) anchor = i;
    }
    if (anchor < 0) continue;
    const key = msgs[anchor].id;
    under.set(key, [...(under.get(key) ?? []), m]);
    anchored.add(m.id);
  }

  const out: Message[] = [];
  const theirs = (m: TalkMessage) => {
    const files = (m.files ?? []).filter(f => f && typeof f.url === 'string' && f.url);
    const made = (m.attachments ?? []).filter(a => a.status === 'done' && a.url)
      .map(a => ({ url: a.url!, ...(a.contentType ? { contentType: a.contentType } : {}) }));
    const failed = (m.attachments ?? []).filter(a => a.status === 'failed');
    // Being made: its held place draws as the file's card (making state); without a place a
    // thinking row under this answer says what is being made.
    const placed: TalkFile[] = [];
    const unplaced: string[] = [];
    for (const a of (m.attachments ?? []).filter(x => x.status === 'making')) {
      const place = a.slot ? thread.places?.[a.slot] : undefined;
      if (place) placed.push(place);
      else if (!unplaced.includes(a.kind)) unplaced.push(a.kind);
    }
    const produced = [...files, ...made, ...placed];
    out.push({
      id: m.id,
      role: 'system',
      content: m.text ?? '',
      // Finished, as any answer is: the row its waiting line stood in now reads 답변완료.
      thinkingText: THINKING_STATUS.DONE,
      ...(produced.length ? { data: { producedFiles: produced } } : {}),
      ...(failed.length
        ? { error: failed.map(a => (a.error ? `${words.failed}: ${a.error}` : words.failed)).join('\n') }
        : {}),
    });
    for (const kind of unplaced) {
      out.push({ id: `talk:making:${m.id}:${kind}`, role: 'system', content: '', isThinking: true, statusText: words.making(kind) });
    }
  };

  for (const m of msgs) {
    if (m.from === 'them') {
      if (!anchored.has(m.id)) theirs(m);
      continue;
    }
    const files = (m.files ?? []).filter(f => f && typeof f.url === 'string' && f.url);
    // A picture sits above the bubble the way an attached picture does in any chat; the rest
    // go in the file strip.
    const picture = files.find(isPicture);
    const rest = files.filter(f => f !== picture);
    out.push({
      id: m.id,
      role: 'user',
      content: m.text ?? '',
      ...(picture ? { image: picture.url } : {}),
      ...(rest.length ? { data: { producedFiles: rest } } : {}),
    });
    if (m.status === 'failed') {
      out.push({ id: `${m.id}:error`, role: 'system', content: '', error: m.error || words.notAnswered });
    }
    for (const a of under.get(m.id) ?? []) theirs(a);
    // The chat's own pending row — 생각중... until the answer takes its place as 답변완료.
    if (m.status === 'waiting' || m.status === 'processing') {
      out.push({ id: `talk:waiting:${m.id}`, role: 'system', content: '', isThinking: true });
    }
  }
  return out;
}

/** A data URL as bytes — the composer holds an attached image that way. */
export function dataUrlToBlob(url: string): Blob | null {
  const m = /^data:([^;,]+)(;base64)?,([\s\S]*)$/.exec(url);
  if (!m) return null;
  try {
    const raw = m[2] ? atob(m[3]) : decodeURIComponent(m[3]);
    const bytes = new Uint8Array(raw.length);
    for (let i = 0; i < raw.length; i++) bytes[i] = raw.charCodeAt(i);
    return new Blob([bytes], { type: m[1] });
  } catch {
    return null;
  }
}

/** Files one line may carry — the partner's `attach` hands out at most this many addresses. */
export const TALK_MAX_FILES = 10;

/** Where the open thread is remembered, beside the open conversation (`firebat_active_conv`). */
export const TALK_STORAGE_KEY = 'firebat_active_talk';

/** Sends one line to the partner, with the files it carries uploaded first through the partner's
 *  signed upload addresses. A file keeps its own name; a pasted picture is named image.<ext>.
 *  Throws with a message the screen can show. */
export async function sendToPartner(
  p: TalkPartner,
  text: string,
  blobs: Blob[],
  words: { unsupported: string; tooLarge: (mb: number) => string; uploadFailed: string; sendFailed: string },
): Promise<void> {
  const files: TalkFile[] = [];
  if (blobs.length) {
    if (!p.attach) throw new Error(words.unsupported);
    const accept = p.accept ?? [];
    for (const b of blobs) {
      if (!b.type || (accept.length && !accept.includes(b.type))) throw new Error(words.unsupported);
      if (p.maxBytes && b.size > p.maxBytes) throw new Error(words.tooLarge(Math.floor(p.maxBytes / 1048576)));
    }
    const res = await apiPost<{ success: boolean; data?: { uploadUrls?: Record<string, string> }; error?: string }>(
      '/api/module/run',
      { module: p.module, data: { action: p.attach, count: blobs.length } },
      { category: 'talk' },
    );
    const urls = Object.values(res.data?.uploadUrls ?? {});
    if (!res.success || urls.length < blobs.length) throw new Error(res.error || words.uploadFailed);
    for (let i = 0; i < blobs.length; i++) {
      const b = blobs[i];
      const r = await fetch(urls[i], { method: 'POST', headers: { 'content-type': b.type }, body: b });
      const body = await r.json().catch(() => null) as { success?: boolean; media?: { url?: string }; error?: string } | null;
      if (!r.ok || !body?.success || !body.media?.url) throw new Error(body?.error || words.uploadFailed);
      const ext = b.type.split('/')[1]?.split('+')[0] || 'bin';
      const own = typeof File !== 'undefined' && b instanceof File && b.name ? b.name : '';
      files.push({ url: body.media.url, name: own || `${i ? `image-${i + 1}` : 'image'}.${ext}`, contentType: b.type });
    }
  }
  const data: Record<string, unknown> = { action: p.send, text };
  if (files.length) data.files = files;
  const res = await apiPost<{ success: boolean; error?: string }>(
    '/api/module/run',
    { module: p.module, data },
    { category: 'talk' },
  );
  if (!res.success) throw new Error(res.error || words.sendFailed);
}
