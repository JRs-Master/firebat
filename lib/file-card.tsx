'use client';

import { createContext, useContext } from 'react';
import React from 'react';
import { Download, FileText, Film, Music } from 'lucide-react';
import { AudioTransport } from './audio-transport';
import { usePublicTranslations } from './i18n';
import { useMediaPhase } from './media-phase';

// ── The file card, shared by every surface that can be handed a document ──────────────────────
// It started life inside the admin markdown renderer (a bare `[x.xlsx](...)` link read as an
// afterthought — 2026-08-10 사용자: "다운로드가 허접"). It lives here because a second surface
// needs the SAME table: an `Image` render block whose src points at a .xlsx is not an image, and
// judging it by what the address can *do* (a document to download) instead of by what the block
// calls itself is the only way that case stops spinning forever on a loading placeholder.
// Office-format colors are semantics, not decoration (green IS excel to every reader), so they
// stand outside the blue/slate palette rule.
export const FILE_CARD_EXTS: Record<string, string> = {
  pptx: 'text-orange-700 bg-orange-50 border-orange-200',
  xlsx: 'text-emerald-700 bg-emerald-50 border-emerald-200',
  docx: 'text-blue-700 bg-blue-50 border-blue-200',
  pdf: 'text-red-700 bg-red-50 border-red-200',
  hwpx: 'text-sky-700 bg-sky-50 border-sky-200',
  hwp: 'text-sky-700 bg-sky-50 border-sky-200',
  mid: 'text-indigo-700 bg-indigo-50 border-indigo-200',
  // Karaoke lyric timing (sing's LRC lane) — neutral: lrc has no brand colour the way excel is
  // green, and purple-by-default is off the table.
  lrc: 'text-slate-600 bg-slate-100 border-slate-200',
};

/** Badge look for an extension the table above does not name. Slate — the palette's neutral;
 *  the coloured entries are semantics (green IS excel), not decoration, so an unknown type gets
 *  no colour rather than a borrowed one. */
const FILE_CARD_NEUTRAL = 'text-slate-600 bg-slate-100 border-slate-200';

export const AUDIO_PLAYER_EXTS = new Set(['mp3', 'wav', 'ogg', 'm4a', 'webm', 'flac']);

/** .webm is either. By address alone it goes to the audio player (the store's webm files were
 *  all sound); where the file's type is known (`video/webm`), that decides — see `playerKind`. */
export const VIDEO_PLAYER_EXTS = new Set(['mp4', 'm4v', 'mov']);

/** Raster images a surface can show in place — the strip hands these to the surface's own image
 *  renderer (the image norms live with the image components, not here). */
export const IMAGE_VIEW_EXTS = new Set(['png', 'jpg', 'jpeg', 'webp', 'gif', 'avif']);

/** Which player a file gets: the extension, except that a known type settles a container that
 *  holds either (.webm with `video/webm` is a video). `null` = no player. */
export function playerKind(ext: string, contentType?: string): 'video' | 'audio' | null {
  const media = (contentType ?? '').split('/')[0];
  if (VIDEO_PLAYER_EXTS.has(ext) || (media === 'video' && AUDIO_PLAYER_EXTS.has(ext))) return 'video';
  if (AUDIO_PLAYER_EXTS.has(ext)) return 'audio';
  return null;
}

/** 볼 수 있는 파일의 카드 — 오디오 카드와 같은 가족, 재생기만 <video> 다. 마크다운 문단 안에
 *  들어가는 자리라 오디오 카드처럼 span 골격을 유지하되, 영상은 위아래로 쌓는 게 자연스러워
 *  타일·이름 줄 아래에 화면이 온다. */
export function VideoFileCard({ href, name, ext, flush }: {
  href: string;
  name: string;
  ext: string;
  /** true drops the card's own vertical margin — for a parent that owns the spacing. */
  flush?: boolean;
}) {
  // Same generating detection as the image doors: a video still being made (image_gen's sibling
  // case — a module's held place) shows "being made" here and turns into the player when the
  // record says done.
  const media = useMediaPhase(href, false);
  const t = usePublicTranslations();
  const waiting = media.phase === 'meta-wait' || media.phase === 'probe-wait';
  const dead = media.phase === 'dead';
  return (
    <span className={`not-prose ${flush ? '' : 'my-1.5 '}block max-w-md px-3 py-2 rounded-xl border border-slate-200 bg-white shadow-sm`}>
      <span className="flex items-center gap-2.5">
        <span className="shrink-0 w-9 h-9 rounded-lg bg-slate-100 border border-slate-200 flex items-center justify-center text-slate-500"><Film size={16} /></span>
        <span className="min-w-0 flex-1 text-[12px] font-semibold text-slate-700 truncate">{name}.{ext}</span>
        {!waiting && !dead && (
          <a className="shrink-0 text-slate-400 hover:text-slate-600" href={media.probeSrc} download title="저장"><Download size={14} /></a>
        )}
      </span>
      {waiting || dead ? (
        <span className="mt-2 flex flex-col items-center justify-center gap-3 w-full aspect-video rounded-lg border border-slate-100 bg-slate-50 text-slate-500">
          {waiting && <span className="w-6 h-6 rounded-full border-2 border-slate-300 border-t-blue-600 animate-spin" aria-hidden="true" />}
          <span className="text-sm">{t(waiting ? 'media_view.generating_video' : 'media_view.video_failed')}</span>
        </span>
      ) : (
        /* 세로(쇼츠) 영상이 폭 기준으로만 잡히면 카드 폭 × ~2배 높이로 채팅을 삼킨다 —
           높이 상한 + object-contain 이 표준 UX (세로는 필러박스, 가로는 그대로).
           모바일 캡은 45vh — 70vh 는 폰에서 세로 영상의 자연 높이와 거의 같아
           "걸려도 안 바뀐 것처럼" 보였다(실측 2026-08-26). sm 이상 = 480px. */
        <video key={media.retryTick} controls preload="metadata" playsInline
          className="mt-2 w-full rounded-lg bg-black object-contain max-h-[45vh] sm:max-h-[480px]"
          src={media.probeSrc} onError={media.onError} onLoadedMetadata={media.onLoad} />
      )}
    </span>
  );
}

/** 들을 수 있는 파일의 카드 — 아이콘 타일 + 이름 + 공통 재생기. 채팅과 공유 페이지가 **같은
 *  카드**를 쓴다(전엔 같은 마크업이 두 벌이라 한쪽만 고쳐질 자리였다).
 *  타일과 재생기 안의 음표는 **다른 말을 한다** — 타일은 이 카드가 무슨 파일인지(다른 확장자
 *  카드들과 같은 자리·같은 모양), 음표는 그 막대가 소리를 다룬다는 것. 하나가 다른 하나를
 *  대신하지 않는다. 마크다운 문단 안에 들어가므로 전부 span 이고, 재생기도 그래서 span 이다. */
export function AudioFileCard({ href, name, ext, flush }: {
  href: string;
  name: string;
  ext: string;
  /** true drops the card's own vertical margin — for a parent that owns the spacing. */
  flush?: boolean;
}) {
  return (
    <span className={`not-prose ${flush ? '' : 'my-1.5 '}flex items-center gap-2.5 max-w-md px-3 py-2 rounded-xl border border-slate-200 bg-white shadow-sm`}>
      <span className="shrink-0 w-9 h-9 rounded-lg bg-slate-100 border border-slate-200 flex items-center justify-center text-slate-500"><Music size={16} /></span>
      <span className="min-w-0 flex-1">
        <span className="block text-[12px] font-semibold text-slate-700 truncate">{name}.{ext}</span>
        <span className="block mt-1">
          <AudioTransport src={href} study={false} preload="none"
            downloads={[{ href, label: '저장' }]} />
        </span>
      </span>
    </span>
  );
}

/** Last path segment of an address, percent-decoded, query/hash dropped. */
function baseNameOf(src: string): string {
  const base = src.split(/[?#]/)[0].split('/').pop() || '';
  try { return decodeURIComponent(base); } catch { return base; }
}

/** `file.tar.gz` → `{ name: 'file.tar', ext: 'gz' }`; no dot → `ext: ''`. */
function splitExt(base: string): { name: string; ext: string } {
  const dot = base.lastIndexOf('.');
  if (dot <= 0) return { name: base, ext: '' };
  return { name: base.slice(0, dot), ext: base.slice(dot + 1).toLowerCase() };
}

/** `{ name, ext }` when the address names a known document/file type, else null.
 *  Path-shape agnostic on purpose — the media route is where these come from today, but an
 *  address that ends in `.xlsx` is a document wherever it is hosted. Query/hash are stripped. */
export function documentTarget(src?: string | null): { name: string; ext: string } | null {
  if (typeof src !== 'string' || !src) return null;
  const { name, ext } = splitExt(baseNameOf(src));
  if (!ext || !FILE_CARD_EXTS[ext]) return null;
  return { name, ext };
}

/** Names the backend recorded for the files a turn produced, keyed by `fileAddressKey`.
 *
 *  A markdown link renders as a card too, and that card used to name itself from the URL — so the
 *  label AND the browser's download name were the storage slug (`…-f834.xlsx`) while the real
 *  name sat unused in `producedFiles` (2026-08-13 사용자 보고). The address is the join key; the
 *  provider is the message, so one bubble's files never name another's.
 */
export const ProducedNames = createContext<Map<string, string>>(new Map());

/** The recorded name for an address, or `null` when this turn produced no such file. */
export function useProducedName(href: string): string | null {
  const names = useContext(ProducedNames);
  if (!names.size) return null;
  return names.get(fileAddressKey(href)) ?? null;
}

/** Download card — one look for markdown file links and for document-pointing Image blocks. */
export function FileCard({ href, name, ext, block, flush }: {
  href: string;
  name: string;
  ext: string;
  /** true renders a <div>-free block-level card (fence/page context); the default `span`
   *  layout is safe inside markdown prose, where a <div> inside a <p> is invalid nesting. */
  block?: boolean;
  /** true drops the card's own vertical margin — for a parent that owns the spacing (a
   *  gap-based strip), where `my-1.5` would stack on top of the gap. */
  flush?: boolean;
}) {
  const label = ext ? `${name}.${ext}` : name;
  const margin = block ? 'my-1 mx-auto' : flush ? '' : 'my-1.5';
  return (
    <a
      href={href}
      download={label}
      className={`not-prose flex items-center gap-2.5 max-w-md px-3 py-2.5 rounded-xl border border-slate-200 bg-white shadow-sm hover:border-blue-300 hover:shadow transition-all group no-underline ${margin}`}
    >
      <span className={`shrink-0 w-10 h-10 rounded-lg border flex flex-col items-center justify-center ${FILE_CARD_EXTS[ext] ?? FILE_CARD_NEUTRAL}`}>
        <FileText size={15} />
        <span className="text-[8px] font-black tracking-wide leading-none mt-0.5">{(ext || 'file').toUpperCase()}</span>
      </span>
      <span className="min-w-0 flex-1 text-[13px] font-semibold text-slate-800 truncate">{label}</span>
      <Download size={16} className="shrink-0 text-slate-300 group-hover:text-blue-500 transition-colors" />
    </a>
  );
}

// ── Produced-file strip ───────────────────────────────────────────────────────────────────────
// Artifact truth must not depend on the model's prose. The backend stamps every file a turn
// really produced onto the assistant message, and this strip renders that list verbatim: a file
// that exists gets a card even when the model forgot to link it, and a turn that produced nothing
// shows nothing no matter what the answer claims (four fabricated-artifact turns measured the
// week of 2026-08-12 — a docx renamed to .pdf in prose, cards for files that were never written).
// The dedup below is what keeps the honest case from paying for it: a file the model DID link
// already renders as a card in the body, and must not appear a second time here.

/** One entry of the backend's `producedFiles`. `name`/`contentType` are advisory — the address
 *  is the only field the strip cannot do without. */
export type ProducedFile = { url: string; name?: string; contentType?: string };

/** Comparable identity for a file address: path only, percent-decoded, query/hash dropped. So
 *  `https://host/user/media/보고서.docx` and `/user/media/%EB%B3%B4%EA%B3%A0%EC%84%9C.docx` are
 *  one file — the body link and the backend record rarely spell it the same way. `''` = unusable. */
export function fileAddressKey(raw: unknown): string {
  if (typeof raw !== 'string') return '';
  let path = raw.trim();
  if (!path) return '';
  if (/^[a-z][a-z0-9+.-]*:\/\//i.test(path)) {
    try { path = new URL(path).pathname; } catch { /* not parseable — compare the raw form */ }
  }
  path = path.split(/[?#]/)[0];
  try { path = decodeURIComponent(path); } catch { /* already decoded, or a stray % */ }
  return path;
}

// Only the forms the markdown pipeline actually turns into an anchor/image count as "already
// shown". A bare `/user/media/x.xlsx` typed into prose stays plain text (remark-gfm autolinks
// http(s)/www, not root-relative paths), so counting it would hide a file that really exists —
// the exact failure this feature was built to end. Code spans are stripped for the same reason.
const LINK_PATTERNS: RegExp[] = [
  /!?\]\(\s*<?([^)\s<>]+)/g,                 // [x](url) and ![x](url)
  /<((?:https?:\/\/|\/)[^>\s]+)>/g,          // <url> autolink
  /https?:\/\/[^\s<>()[\]"'`]+/g,            // bare autolinked url (whole match)
  /(?:href|src)\s*=\s*["']([^"']+)["']/gi,   // inline HTML — rehypeRaw renders these
];

/** Address keys the given markdown already renders as a link, image or card. */
export function renderedFileAddresses(text: unknown): Set<string> {
  const out = new Set<string>();
  if (typeof text !== 'string' || !text) return out;
  const body = text.replace(/```[\s\S]*?```/g, ' ').replace(/`[^`\n]*`/g, ' ');
  for (const re of LINK_PATTERNS) {
    re.lastIndex = 0;
    let m: RegExpExecArray | null;
    while ((m = re.exec(body)) !== null) {
      const key = fileAddressKey(m[1] ?? m[0]);
      if (key) out.add(key);
    }
  }
  return out;
}

// The three readers below take any stored message (chat bubble or share snapshot) — one copy,
// so the share page draws the same strip as the chat instead of a narrower copy of it.

/** The turn's produced files. Canonical home = the message `data` payload (Rust
 *  `message_data_json`), which is what both surfaces persist and replay; a top-level
 *  `producedFiles` (the shape data_json badges take) is accepted too so neither wiring order
 *  leaves the strip blank. Anything else → empty, i.e. no strip. */
export function producedFilesOf(msg: unknown): ProducedFile[] {
  if (!msg || typeof msg !== 'object') return [];
  const m = msg as Record<string, unknown>;
  const data = m.data;
  const fromData = data && typeof data === 'object' && !Array.isArray(data)
    ? (data as Record<string, unknown>).producedFiles
    : undefined;
  const raw = Array.isArray(fromData) ? fromData : m.producedFiles;
  return Array.isArray(raw) ? (raw as ProducedFile[]) : [];
}

/** The markdown this bubble ACTUALLY renders — its links are the ones the reader can already
 *  see, so the strip subtracts them. The precedence below mirrors the render branch: blocks win
 *  over `content`, and the two texts are NOT interchangeable. Measured 2026-08-12: the answer
 *  arrived twice — `content` carried a live markdown link to the xlsx, the text block carried
 *  the same link wrapped in backticks (the model quoted it as code). Reading both made the strip
 *  believe the file was already on screen and suppress its card, while the screen showed a code
 *  span nobody can click: the produced file had no card at all. Only what renders counts. */
export function messageBodyMarkdown(msg: unknown): string {
  const m = (msg && typeof msg === 'object' ? msg : {}) as { data?: unknown; content?: unknown };
  const blocks = (m.data && typeof m.data === 'object' && !Array.isArray(m.data) ? m.data as { blocks?: unknown[] } : undefined)?.blocks;
  if (Array.isArray(blocks) && blocks.length > 0) {
    const parts: string[] = [];
    for (const b of blocks) {
      const bo = b as Record<string, unknown> | null;
      if (bo && typeof bo === 'object' && typeof bo.text === 'string') parts.push(bo.text);
    }
    return parts.join('\n\n');
  }
  return typeof m.content === 'string' ? m.content : '';
}

/** Addresses the bubble shows outside markdown: a component block's own address prop. An Image
 *  block pointing at a .xlsx degrades to the very same FileCard (lib/file-card), so a produced
 *  file delivered that way is already on screen. Shallow by design — a URL buried in chart data
 *  is not a card, and treating it as one would suppress a real file. */
export function blockFileAddresses(msg: unknown): string[] {
  const data = msg && typeof msg === 'object' ? (msg as { data?: unknown }).data : undefined;
  const blocks = (data && typeof data === 'object' && !Array.isArray(data) ? data as { blocks?: unknown[] } : undefined)?.blocks;
  if (!Array.isArray(blocks)) return [];
  const out: string[] = [];
  for (const b of blocks) {
    const props = (b as { props?: unknown } | null)?.props;
    if (!props || typeof props !== 'object') continue;
    for (const k of ['src', 'url', 'href']) {
      const v = (props as Record<string, unknown>)[k];
      if (typeof v === 'string' && v) out.push(v);
    }
  }
  return out;
}

/** Deterministic card strip for the files a turn produced. Renders nothing when `files` is
 *  absent/empty or when every entry is already linked in the body — so a message without the
 *  field (every message written before this shipped) renders exactly as it did. */
export function ProducedFileStrip({ files, bodyText, shownAddresses, renderImage }: {
  files: unknown;
  /** The message's own markdown (answer text + text blocks) — its links are deduped away. */
  bodyText?: string;
  /** Extra addresses the bubble already shows outside markdown (e.g. an Image block whose src
   *  is a .xlsx, which degrades to this very card). */
  shownAddresses?: Array<string | undefined>;
  /** The surface's image renderer (with its generating detection). Absent = images get the
   *  download card like any other file. */
  renderImage?: (href: string, name: string) => React.ReactNode;
}) {
  const seen = renderedFileAddresses(bodyText);
  for (const a of shownAddresses ?? []) {
    const key = fileAddressKey(a);
    if (key) seen.add(key);
  }
  const cards: Array<{ key: string; href: string; name: string; ext: string; type: string }> = [];
  for (const raw of Array.isArray(files) ? files : []) {
    const entry = raw as ProducedFile | null;
    const href = typeof entry?.url === 'string' ? entry.url.trim() : '';
    const key = fileAddressKey(href);
    // `seen` grows as we go, so a list that names the same file twice still yields one card.
    if (!key || seen.has(key)) continue;
    seen.add(key);
    const fromUrl = splitExt(baseNameOf(href));
    const declared = typeof entry?.name === 'string' && entry.name.trim()
      ? splitExt(entry.name.trim())
      : null;
    const name = declared?.name || fromUrl.name || key;
    const ext = declared?.ext || fromUrl.ext || '';
    const type = typeof entry?.contentType === 'string' ? entry.contentType.trim().toLowerCase() : '';
    cards.push({ key, href, name, ext, type });
  }
  if (cards.length === 0) return null;
  // A file reads as what it is, the same as a body link to it (MediaLink): a video plays, a
  // sound plays, an image shows — and one still being made says so in place. The kind comes from
  // the address, which is what the file really is; documents stay download cards.
  const shown: React.ReactNode[] = [];
  const downloads: React.ReactNode[] = [];
  for (const c of cards) {
    const kind = splitExt(baseNameOf(c.href)).ext || c.ext;
    const player = playerKind(kind, c.type);
    if (player === 'video') shown.push(<VideoFileCard key={c.key} href={c.href} name={c.name} ext={kind} flush />);
    else if (player === 'audio') shown.push(<AudioFileCard key={c.key} href={c.href} name={c.name} ext={kind} flush />);
    else if (renderImage && IMAGE_VIEW_EXTS.has(kind)) shown.push(<React.Fragment key={c.key}>{renderImage(c.href, c.name)}</React.Fragment>);
    else downloads.push(<FileCard key={c.key} href={c.href} name={c.name} ext={c.ext} flush />);
  }
  return (
    <div className="not-prose flex flex-col gap-2">
      {shown}
      {/* Several download cards share one width, two to a row, whatever their names; one card
          keeps its own width. */}
      {downloads.length === 1 && <div className="flex">{downloads}</div>}
      {downloads.length > 1 && <div className="grid grid-cols-2 gap-2 max-w-3xl">{downloads}</div>}
    </div>
  );
}

// ── 미디어 링크 → 카드 승격, 한 곳 ───────────────────────────────────────────────────────────
// A markdown link whose address is one of our media files should read as the file, not as
// prose: office files get the typed download card, audio gets the inline player. This started
// in the admin chat, was copied for the share page, and was about to be copied a third time
// for published pages — three surfaces, one behavior, so the component lives here now.
// Name preference: the name the backend recorded for this turn's produced files (chat only —
// the context is empty on other surfaces) → the text the author put in the brackets → the
// address slug.
export const MEDIA_LINK_RE = /^\/(?:user|system)\/(?:hub\/[^?#]+\/)?media\/([^/?#]+)\.([a-z0-9]+)(?:[?#].*)?$/i;

export function MediaLink({ href, children, fallbackClassName = 'text-blue-600 hover:text-blue-800 underline', ...props }: {
  href?: string;
  children?: React.ReactNode;
  /** 승격되지 않는 보통 링크의 모양 — 표면(채팅·공유·페이지)이 자기 톤을 정한다. */
  fallbackClassName?: string;
  [key: string]: unknown;
}) {
  const recorded = useProducedName(typeof href === 'string' ? href : '');
  const m = typeof href === 'string' ? href.match(MEDIA_LINK_RE) : null;
  const ext = m?.[2]?.toLowerCase() ?? '';
  if (m && (FILE_CARD_EXTS[ext] || AUDIO_PLAYER_EXTS.has(ext) || VIDEO_PLAYER_EXTS.has(ext))) {
    const text = (Array.isArray(children) ? children : [children])
      .filter((c): c is string => typeof c === 'string').join('').trim();
    const slug = (() => { try { return decodeURIComponent(m[1]); } catch { return m[1]; } })();
    const name = (recorded || text || slug).replace(new RegExp(`\.${ext}$`, 'i'), '');
    if (AUDIO_PLAYER_EXTS.has(ext)) return <AudioFileCard href={href!} name={name} ext={ext} />;
    if (VIDEO_PLAYER_EXTS.has(ext)) return <VideoFileCard href={href!} name={name} ext={ext} />;
    return <FileCard href={href!} name={name} ext={ext} />;
  }
  return (
    <a className={fallbackClassName} target="_blank" rel="noopener noreferrer" href={href} {...(props as object)}>
      {children}
    </a>
  );
}
