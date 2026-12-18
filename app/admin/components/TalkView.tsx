'use client';

// ── Talking with a module's partner (config `talk: {send, read, attach?, label?}`) ────────────
// Some modules front someone who answers on their own time — an outside assistant woken by a
// ping, say. The owner talks with them here directly: no Firebat model in between, so nothing
// here runs tools. `send` takes {text, files?: [{url, name, contentType}]}; `read` returns
//   {messages: [{id, from: 'me'|'them', text, at, files?, status?, error?,
//                attachments?: [{kind, status, url?, error?}]}], waiting}
// `attach` returns upload addresses (`_uploadSlots` → data.uploadUrls) for the files a message
// will carry; the module's `upload` declaration decides the types and the size.
// `waiting` = something is still to come (an answer, or a file being made), and the thread is
// read often until it arrives. Message ids sort in time order, which is what unread uses.
// The partner's text is markdown from outside: rendered without raw HTML.

import { useCallback, useEffect, useRef, useState } from 'react';
import { Loader2, Send, ImageIcon, Film, Paperclip, X, AlertCircle } from 'lucide-react';
import ReactMarkdown from 'react-markdown';
import remarkGfm from 'remark-gfm';
import { apiPost } from '../../../lib/api-fetch';
import { usePolling } from '../../../lib/hooks/use-polling';
import { useTranslations, useLang } from '../../../lib/i18n';
import { useAdminTimezone, formatInTz } from '../hooks/use-admin-timezone';
import { logger } from '../../../lib/util/logger';
import { MediaLink, ProducedFileStrip } from '../../../lib/file-card';
import { MdImg } from '../../(user)/[...slug]/components';

export type TalkPartner = {
  module: string;
  send: string;
  read: string;
  label: unknown;
  attach?: string;
  accept?: string[];
  maxBytes?: number;
};

export type TalkFile = { url: string; name?: string; contentType?: string };
export type TalkAttachment = { kind: string; status: 'making' | 'done' | 'failed'; url?: string; error?: string };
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
export type TalkThread = { messages: TalkMessage[]; waiting: boolean };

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
  const res = await apiPost<{ success: boolean; data?: Partial<TalkThread>; error?: string }>(
    '/api/module/run',
    { module: p.module, data: { action: p.read } },
    { category: 'talk' },
  );
  if (!res.success) throw new Error(res.error || 'read failed');
  return {
    messages: Array.isArray(res.data?.messages) ? res.data!.messages as TalkMessage[] : [],
    waiting: !!res.data?.waiting,
  };
}

/** The newest message from the partner — what "seen" and "unread" compare. */
export function latestTheirs(messages: TalkMessage[]): string {
  for (let i = messages.length - 1; i >= 0; i--) if (messages[i].from === 'them') return messages[i].id;
  return '';
}

const SEEN_KEY = 'firebat_talk_seen';
export function talkSeen(): Record<string, string> {
  try { return JSON.parse(localStorage.getItem(SEEN_KEY) || '{}') ?? {}; } catch { return {}; }
}
function markSeen(module: string, id: string) {
  if (!id) return;
  const seen = talkSeen();
  if ((seen[module] ?? '') >= id) return;
  seen[module] = id;
  try { localStorage.setItem(SEEN_KEY, JSON.stringify(seen)); } catch { /* private mode — unread just stays */ }
}

const FAST_MS = 4000;
const SLOW_MS = 20000;

// Types browsers often leave blank or name after a local program (Windows calls .csv an Excel
// file). The extension decides only when the browser's own type is not one the module takes.
const EXT_TYPES: Record<string, string> = {
  md: 'text/markdown', markdown: 'text/markdown', csv: 'text/csv', txt: 'text/plain',
  hwpx: 'application/vnd.hancom.hwpx', zip: 'application/zip', pdf: 'application/pdf',
  png: 'image/png', jpg: 'image/jpeg', jpeg: 'image/jpeg', webp: 'image/webp', gif: 'image/gif',
  mp4: 'video/mp4', webm: 'video/webm', mov: 'video/quicktime',
  docx: 'application/vnd.openxmlformats-officedocument.wordprocessingml.document',
  xlsx: 'application/vnd.openxmlformats-officedocument.spreadsheetml.sheet',
  pptx: 'application/vnd.openxmlformats-officedocument.presentationml.presentation',
};

function extOf(name: string): string {
  const i = name.lastIndexOf('.');
  return i >= 0 ? name.slice(i + 1).toLowerCase() : '';
}

/** The type to post a file as, or '' when the partner takes neither its type nor its extension's. */
function typeFor(file: File, accept: string[]): string {
  if (file.type && accept.includes(file.type)) return file.type;
  const byExt = EXT_TYPES[extOf(file.name)];
  return byExt && accept.includes(byExt) ? byExt : '';
}

/** The picker's filter: the accepted types plus the extensions that stand for them. */
function pickerAccept(accept: string[]): string {
  const exts = Object.entries(EXT_TYPES).filter(([, t]) => accept.includes(t)).map(([e]) => '.' + e);
  return [...accept, ...exts].join(',');
}

type Outgoing = {
  key: string;
  name: string;
  type: string;
  file: File;
  state: 'uploading' | 'done' | 'failed';
  url?: string;
  error?: string;
};

// The partner's markdown — the chat's link and media behaviour, no raw HTML.
const mdComponents = {
  p: (props: any) => <p className="mb-2 last:mb-0" {...props} />,
  ul: (props: any) => <ul className="list-disc list-outside ml-5 mb-2 space-y-1" {...props} />,
  ol: (props: any) => <ol className="list-decimal list-outside ml-5 mb-2 space-y-1" {...props} />,
  h1: (props: any) => <h3 className="text-[16px] font-bold mt-3 mb-1" {...props} />,
  h2: (props: any) => <h3 className="text-[15px] font-bold mt-3 mb-1" {...props} />,
  h3: (props: any) => <h4 className="text-[15px] font-semibold mt-2 mb-1" {...props} />,
  strong: (props: any) => <strong className="font-bold text-slate-900" {...props} />,
  a: (props: any) => <MediaLink {...props} />,
  img: (props: any) => <MdImg src={props.src} alt={props.alt} />,
  blockquote: (props: any) => <blockquote className="border-l-2 border-slate-300 pl-3 text-slate-600 mb-2" {...props} />,
  hr: () => <hr className="border-slate-200 my-3" />,
  pre: ({ children }: any) => <pre className="mb-2 p-3 rounded-lg bg-slate-100 text-[13px] overflow-x-auto">{children}</pre>,
  code: ({ className, children, ...props }: any) => {
    const text = String(children);
    const block = /language-/.test(className || '') || text.includes('\n');
    return block
      ? <code className="font-mono" {...props}>{children}</code>
      : <code className="px-1 py-0.5 rounded bg-slate-100 text-[13px] font-mono" {...props}>{children}</code>;
  },
  table: (props: any) => (
    <div className="overflow-x-auto mb-2"><table className="min-w-full text-[13px] border-collapse" {...props} /></div>
  ),
  th: (props: any) => <th className="px-2 py-1 border-b border-slate-200 text-left font-bold" {...props} />,
  td: (props: any) => <td className="px-2 py-1 border-b border-slate-100 align-top" {...props} />,
};

export function TalkView({ partner, onSeen }: { partner: TalkPartner; onSeen?: (module: string) => void }) {
  const t = useTranslations();
  const { lang } = useLang();
  const tz = useAdminTimezone();
  const [thread, setThread] = useState<TalkThread | null>(null);
  const [loadFailed, setLoadFailed] = useState(false);
  const [text, setText] = useState('');
  const [outgoing, setOutgoing] = useState<Outgoing[]>([]);
  const [sending, setSending] = useState(false);
  const [sendFailed, setSendFailed] = useState('');
  const scrollRef = useRef<HTMLDivElement>(null);
  const inputRef = useRef<HTMLTextAreaElement>(null);
  const fileRef = useRef<HTMLInputElement>(null);
  const lastIdRef = useRef('');

  const load = useCallback(async () => {
    try {
      const th = await readTalk(partner);
      setThread(th);
      setLoadFailed(false);
      markSeen(partner.module, latestTheirs(th.messages));
      onSeen?.(partner.module);
    } catch (e) {
      logger.debug('talk', 'read failed', { error: e });
      setLoadFailed(true);
    }
  }, [partner, onSeen]);

  useEffect(() => { setThread(null); setOutgoing([]); lastIdRef.current = ''; }, [partner.module]);
  usePolling({ interval: thread?.waiting ? FAST_MS : SLOW_MS, onTick: load });

  // Follow the newest message — only when one arrives, so reading back up is not yanked down.
  useEffect(() => {
    const last = thread?.messages[thread.messages.length - 1]?.id ?? '';
    if (last && last !== lastIdRef.current) {
      lastIdRef.current = last;
      requestAnimationFrame(() => {
        const el = scrollRef.current;
        if (el) el.scrollTop = el.scrollHeight;
      });
    }
  }, [thread]);

  const patch = (key: string, p: Partial<Outgoing>) =>
    setOutgoing(prev => prev.map(o => (o.key === key ? { ...o, ...p } : o)));

  const addFiles = async (files: File[]) => {
    if (!partner.attach || files.length === 0) return;
    const accept = partner.accept ?? [];
    const limit = partner.maxBytes ?? 0;
    const items: Outgoing[] = files.map((file, i) => {
      const type = typeFor(file, accept);
      const base = { key: `${Date.now()}-${i}-${file.name}`, name: file.name, type, file };
      if (!type) return { ...base, state: 'failed' as const, error: t('talk.unsupported') };
      if (limit && file.size > limit) {
        return { ...base, state: 'failed' as const, error: t('talk.too_large', { mb: Math.floor(limit / 1048576) }) };
      }
      return { ...base, state: 'uploading' as const };
    });
    setOutgoing(prev => [...prev, ...items]);
    const ready = items.filter(o => o.state === 'uploading');
    if (ready.length === 0) return;
    let urls: string[] = [];
    try {
      const res = await apiPost<{ success: boolean; data?: { uploadUrls?: Record<string, string> }; error?: string }>(
        '/api/module/run',
        { module: partner.module, data: { action: partner.attach, count: ready.length } },
        { category: 'talk' },
      );
      urls = Object.values(res.data?.uploadUrls ?? {});
      if (!res.success || urls.length < ready.length) throw new Error(res.error || 'no upload address');
    } catch (e) {
      const error = e instanceof Error ? e.message : t('talk.upload_failed');
      ready.forEach(o => patch(o.key, { state: 'failed', error }));
      return;
    }
    await Promise.all(ready.map(async (o, i) => {
      try {
        const r = await fetch(urls[i], { method: 'POST', headers: { 'content-type': o.type }, body: o.file });
        const body = await r.json().catch(() => null) as { success?: boolean; media?: { url?: string }; error?: string } | null;
        if (!r.ok || !body?.success || !body.media?.url) throw new Error(body?.error || `HTTP ${r.status}`);
        patch(o.key, { state: 'done', url: body.media.url });
      } catch (e) {
        patch(o.key, { state: 'failed', error: e instanceof Error ? e.message : t('talk.upload_failed') });
      }
    }));
  };

  const uploading = outgoing.some(o => o.state === 'uploading');
  const ready = outgoing.filter(o => o.state === 'done' && o.url);
  const canSend = !sending && !uploading && (!!text.trim() || ready.length > 0);

  const send = async () => {
    if (!canSend) return;
    const body = text.trim();
    setSending(true);
    setSendFailed('');
    try {
      const data: Record<string, unknown> = { action: partner.send, text: body };
      if (ready.length) data.files = ready.map(o => ({ url: o.url, name: o.name, contentType: o.type }));
      const res = await apiPost<{ success: boolean; error?: string }>(
        '/api/module/run',
        { module: partner.module, data },
        { category: 'talk' },
      );
      if (!res.success) { setSendFailed(res.error || t('talk.send_failed')); return; }
      setText('');
      setOutgoing([]);
      if (inputRef.current) inputRef.current.style.height = 'auto';
      await load();
    } catch (e) {
      setSendFailed(e instanceof Error ? e.message : t('talk.send_failed'));
    } finally {
      setSending(false);
    }
  };

  const onKeyDown = (e: React.KeyboardEvent<HTMLTextAreaElement>) => {
    // Same keys as the chat: on a touch keyboard Enter is a new line and the button sends.
    if (window.matchMedia('(pointer: coarse)').matches) return;
    if (e.nativeEvent.isComposing) return;
    if (e.key === 'Enter' && !e.shiftKey) { e.preventDefault(); void send(); }
  };

  const messages = thread?.messages ?? [];
  const awaitingAnswer = messages.some(m => m.from === 'me' && (m.status === 'waiting' || m.status === 'processing'));
  const name = talkLabel(partner, lang);

  return (
    <div className="absolute inset-0 z-40 flex flex-col bg-slate-50">
      <div ref={scrollRef} className="flex-1 overflow-y-auto px-3 md:px-12 pt-4 md:pt-16 scrolltext">
        <div className="w-full md:w-[70%] max-w-6xl mx-auto flex flex-col gap-4 pb-6">
          <div className="text-[13px] font-bold text-slate-500">{name}</div>
          {thread === null && !loadFailed && (
            <div className="flex justify-center py-10"><Loader2 size={18} className="animate-spin text-slate-400" /></div>
          )}
          {loadFailed && <p className="text-[12px] text-red-500">{t('talk.load_failed')}</p>}
          {messages.map(m => {
            const mine = m.from === 'me';
            return (
              <div key={m.id} className={`flex flex-col gap-1.5 max-w-[85%] ${mine ? 'self-end items-end' : 'self-start items-start'}`}>
                {(m.files ?? []).length > 0 && (
                  <div className="w-full max-w-md">
                    <ProducedFileStrip files={m.files} renderImage={(href, n) => <MdImg src={href} alt={n} />} />
                  </div>
                )}
                {m.text && (mine ? (
                  <div className="px-3.5 py-2 rounded-2xl rounded-br-md bg-blue-600 text-white text-[15px] leading-relaxed whitespace-pre-wrap break-words">
                    {m.text}
                  </div>
                ) : (
                  <div className="px-3.5 py-2 rounded-2xl rounded-bl-md bg-white border border-slate-200 text-slate-800 text-[15px] leading-relaxed break-words min-w-0 max-w-full">
                    <ReactMarkdown remarkPlugins={[remarkGfm]} components={mdComponents}>{m.text}</ReactMarkdown>
                  </div>
                ))}
                {(m.attachments ?? []).map((a, i) => <TalkAttachmentView key={i} a={a} />)}
                {mine && m.status === 'failed' && (
                  <span className="flex items-center gap-1 text-[12px] text-red-500" title={m.error || undefined}>
                    <AlertCircle size={12} /> {t('talk.not_answered')}
                  </span>
                )}
                {m.at && <span className="text-[10px] text-slate-400 tabular-nums">{formatInTz(Date.parse(m.at), tz)}</span>}
              </div>
            );
          })}
          {awaitingAnswer && (
            <div className="self-start flex items-center gap-1.5 text-[12px] text-slate-400">
              <Loader2 size={12} className="animate-spin" /> {t('talk.waiting')}
            </div>
          )}
        </div>
      </div>
      <div className="shrink-0 px-4 md:px-12 pt-2 pb-3 sm:pb-8">
        <div className="w-full md:w-[70%] max-w-6xl mx-auto flex flex-col gap-1">
          <div className="flex flex-col gap-1.5 bg-white border border-slate-300 rounded-2xl shadow-xl focus-within:border-blue-500 focus-within:ring-4 focus-within:ring-blue-100/50 transition-all px-2 py-2">
            {outgoing.length > 0 && (
              <div className="flex flex-wrap gap-1.5 px-1">
                {outgoing.map(o => (
                  <span
                    key={o.key}
                    title={o.error || o.name}
                    className={`inline-flex items-center gap-1.5 max-w-full pl-2.5 pr-1 py-1 rounded-lg border text-[12px] ${
                      o.state === 'failed' ? 'border-red-200 bg-red-50 text-red-600' : 'border-slate-200 bg-slate-50 text-slate-700'
                    }`}
                  >
                    {o.state === 'uploading' ? <Loader2 size={12} className="shrink-0 animate-spin" />
                      : o.state === 'failed' ? <AlertCircle size={12} className="shrink-0" />
                      : <Paperclip size={12} className="shrink-0" />}
                    <span className="truncate max-w-[180px]">{o.name}</span>
                    {o.state === 'failed' && o.error && <span className="truncate max-w-[160px]">{o.error}</span>}
                    <button
                      type="button"
                      onClick={() => setOutgoing(prev => prev.filter(x => x.key !== o.key))}
                      aria-label={t('talk.remove')}
                      className="shrink-0 p-0.5 rounded text-slate-400 hover:text-slate-700 active:bg-slate-200"
                    >
                      <X size={12} />
                    </button>
                  </span>
                ))}
              </div>
            )}
            <div className="flex items-end gap-2">
              {partner.attach && (
                <>
                  <button
                    type="button"
                    onClick={() => fileRef.current?.click()}
                    aria-label={t('talk.attach')}
                    className="shrink-0 h-9 w-9 rounded-xl text-slate-500 hover:text-slate-800 hover:bg-slate-100 active:bg-slate-200 flex items-center justify-center transition-colors"
                  >
                    <Paperclip size={18} />
                  </button>
                  <input
                    ref={fileRef}
                    type="file"
                    multiple
                    accept={pickerAccept(partner.accept ?? [])}
                    className="hidden"
                    onChange={e => {
                      const picked = Array.from(e.currentTarget.files ?? []);
                      e.currentTarget.value = '';
                      void addFiles(picked);
                    }}
                  />
                </>
              )}
              <textarea
                ref={inputRef}
                value={text}
                onChange={e => setText(e.target.value)}
                onKeyDown={onKeyDown}
                onInput={e => { const el = e.currentTarget; el.style.height = 'auto'; el.style.height = Math.min(el.scrollHeight, 200) + 'px'; }}
                rows={1}
                name="talkInput"
                autoComplete="off"
                aria-label={t('talk.placeholder')}
                placeholder={t('talk.placeholder')}
                className="flex-1 min-w-0 px-2 py-1.5 bg-transparent outline-none resize-none text-[16px] leading-relaxed text-slate-800 max-h-[200px] overflow-y-auto"
              />
              <button
                onClick={() => void send()}
                disabled={!canSend}
                aria-label={t('talk.send')}
                className="shrink-0 h-9 w-9 rounded-xl bg-slate-800 hover:bg-slate-900 border border-slate-700 text-white flex items-center justify-center shadow-md active:bg-black disabled:opacity-40 transition-colors"
              >
                {sending ? <Loader2 size={16} className="animate-spin" /> : <Send size={16} />}
              </button>
            </div>
          </div>
          {sendFailed && <p className="text-[12px] text-red-500 px-1">{t('talk.send_failed')}: {sendFailed}</p>}
        </div>
      </div>
    </div>
  );
}

function TalkAttachmentView({ a }: { a: TalkAttachment }) {
  const t = useTranslations();
  const video = a.kind === 'video';
  if (a.status === 'done' && a.url) {
    return video
      ? <video src={a.url} controls playsInline preload="metadata" className="w-full max-w-sm rounded-xl border border-slate-200 bg-black" />
      : <a href={a.url} target="_blank" rel="noopener noreferrer"><img src={a.url} alt="" className="w-full max-w-sm rounded-xl border border-slate-200" /></a>;
  }
  if (a.status === 'failed') {
    return <p className="text-[12px] text-red-500">{t('talk.failed')}{a.error ? `: ${a.error}` : ''}</p>;
  }
  return (
    <div className="w-64 max-w-full aspect-video rounded-xl border border-dashed border-slate-300 bg-white flex flex-col items-center justify-center gap-2 text-slate-400">
      {video ? <Film size={20} /> : <ImageIcon size={20} />}
      <span className="flex items-center gap-1.5 text-[12px]">
        <Loader2 size={12} className="animate-spin" /> {t(video ? 'talk.making_video' : 'talk.making_image')}
      </span>
    </div>
  );
}
