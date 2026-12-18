// ── Talking with a module's partner (config `talk: {send, read, attach?, label?, icon?}`) ───────
// Some modules front someone who answers on their own time — an outside assistant woken by a
// ping, say. The owner talks with them in the chat window itself: no Firebat model in between, so
// nothing here runs tools. `send` takes {text, files?: [{url, name, contentType}]}; `read` returns
//   {messages: [{id, from: 'me'|'them', text, at, files?, status?, error?,
//                attachments?: [{kind, slot?, status, url?, error?}]}], waiting}
// A file still being made already has a place in the media store; the module re-holds it
// (`_mediaPending`, idempotent) and the place comes back as data.pendingMedia [{slot, url}], so
// the chat shows that file's own card in its making state, as it does for any file being made.
// `attach` returns upload addresses (`_uploadSlots` → data.uploadUrls) for the files a message
// will carry; the module's `upload` declaration decides the types and the size. `icon` is a file in
// the module folder, handed to the screen as a data URL.
// `waiting` = something is still to come (an answer, or a file being made), and the thread is
// read often until it arrives. Message ids sort in time order, which is what unread uses.

import { apiPost } from '../../../lib/api-fetch';
import type { Message } from '../types';

export type TalkPartner = {
  module: string;
  send: string;
  read: string;
  label: unknown;
  attach?: string;
  accept?: string[];
  maxBytes?: number;
  /** The module's declared icon as a data URL — the chat's avatar for this partner. */
  icon?: string;
};

export type TalkFile = { url: string; name?: string; contentType?: string };
export type TalkAttachment = { kind: string; slot?: string; status: 'making' | 'done' | 'failed'; url?: string; error?: string };
export type TalkMessage = {
  id: string;
  from: 'me' | 'them';
  text: string;
  at?: string;
  files?: TalkFile[];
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
 *  the owner's lines are user turns, the partner's are answers. A line the partner did not answer
 *  becomes an answer carrying the error; a thread still waiting ends in the thinking row, which
 *  names what is awaited — an answer, or a file the partner is making. */
export function talkToMessages(
  thread: TalkThread,
  words: { notAnswered: string; failed: string; waiting: string; making: (kind: string) => string },
): Message[] {
  const out: Message[] = [];
  let making = '';
  let answerDue = false;
  for (const m of thread.messages) {
    const files = (m.files ?? []).filter(f => f && typeof f.url === 'string' && f.url);
    if (m.from === 'me') {
      if (m.status === 'waiting' || m.status === 'processing') answerDue = true;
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
      continue;
    }
    const made = (m.attachments ?? []).filter(a => a.status === 'done' && a.url).map(a => ({ url: a.url! }));
    const failed = (m.attachments ?? []).filter(a => a.status === 'failed');
    // Being made: its held place draws as the file's card (making state); without a place the
    // thinking row says what is being made.
    const placed: TalkFile[] = [];
    for (const a of (m.attachments ?? []).filter(x => x.status === 'making')) {
      const place = a.slot ? thread.places?.[a.slot] : undefined;
      if (place) placed.push(place);
      else making = a.kind;
    }
    const produced = [...files, ...made, ...placed];
    out.push({
      id: m.id,
      role: 'system',
      content: m.text ?? '',
      ...(produced.length ? { data: { producedFiles: produced } } : {}),
      ...(failed.length
        ? { error: failed.map(a => (a.error ? `${words.failed}: ${a.error}` : words.failed)).join('\n') }
        : {}),
    });
  }
  if (answerDue || making) {
    const statusText = making && !answerDue ? words.making(making) : words.waiting;
    out.push({ id: 'talk:waiting', role: 'system', content: '', isThinking: true, statusText });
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

/** Sends one line to the partner, with the files it carries uploaded first through the partner's
 *  signed upload addresses. Throws with a message the screen can show. */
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
      files.push({ url: body.media.url, name: `${i ? `image-${i + 1}` : 'image'}.${ext}`, contentType: b.type });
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
