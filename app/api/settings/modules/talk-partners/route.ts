import { NextResponse } from 'next/server';
import { withAuth } from '../../../../../lib/with-api-error';
import { listSystem, listUser, getConfig } from '../../../../../lib/api-gen/module';
import { readFileBinary } from '../../../../../lib/api-gen/storage';

type Partner = {
  module: string;
  send: string;
  read: string;
  label: unknown;
  /** Action that hands out upload addresses for files the owner sends (`_uploadSlots`). */
  attach?: string;
  /** Action that empties the thread — the row offers 비우기 only when declared. */
  clear?: string;
  /** What the module's `upload` declaration takes — the picker offers these, nothing else. */
  accept?: string[];
  maxBytes?: number;
  /** `talk.icon` as a data URL — the partner's avatar in the chat. */
  icon?: string;
};

const ICON_TYPES: Record<string, string> = { svg: 'image/svg+xml', png: 'image/png', webp: 'image/webp' };
const ICON_MAX_BYTES = 64 * 1024;

/** The declared icon file, read from the module's own folder. A bare file name only — no folder
 *  part, so it cannot point outside the module — of a picture type, small enough to inline. */
async function talkIcon(scope: string, module: string, file: unknown): Promise<string | undefined> {
  if (typeof file !== 'string') return undefined;
  const name = file.trim();
  if (!/^[A-Za-z0-9_-][A-Za-z0-9._-]*$/.test(name)) return undefined;
  const type = ICON_TYPES[name.slice(name.lastIndexOf('.') + 1).toLowerCase()];
  if (!type) return undefined;
  const root = scope === 'user' ? 'user' : 'system';
  const read = await readFileBinary({ path: `${root}/modules/${module}/${name}` });
  const f = read.ok ? (read.data as { base64?: string; size?: number } | undefined) : undefined;
  if (!f?.base64 || !f.size || f.size > ICON_MAX_BYTES) return undefined;
  return `data:${type};base64,${f.base64}`;
}

/** GET /api/settings/modules/talk-partners — which modules the owner can talk with directly.
 *
 *  Derived from declarations: an enabled module whose config declares
 *  `talk: { send, read, attach?, clear?, label?, icon? }` is a conversation partner — `send` takes
 *  `{text, files?}`, `read` returns the thread, `attach` returns upload addresses (its `upload`
 *  declaration sets the types and size), `icon` names a picture in the module folder. The chat
 *  screen pins one row per partner above the conversations and opens its thread in the chat. */
export const GET = withAuth(async () => {
  const [sys, usr] = await Promise.all([listSystem(), listUser()]);
  const mods = [...(sys.ok ? sys.data : []), ...(usr.ok ? usr.data : [])]
    .filter((m) => (m as { enabled?: boolean }).enabled);
  const partners: Partner[] = [];
  await Promise.all(mods.map(async (m) => {
    const cfg = await getConfig({ name: m.name });
    if (!cfg.ok || !cfg.data || typeof cfg.data !== 'object') return;
    const config = cfg.data as { talk?: unknown; upload?: unknown };
    const decl = config.talk as { send?: unknown; read?: unknown; attach?: unknown; clear?: unknown; label?: unknown; icon?: unknown } | undefined;
    if (!decl || typeof decl.send !== 'string' || typeof decl.read !== 'string') return;
    if (partners.some((p) => p.module === m.name)) return;
    const partner: Partner = { module: m.name, send: decl.send, read: decl.read, label: decl.label ?? null };
    const upload = config.upload as { types?: unknown; maxBytes?: unknown } | undefined;
    if (typeof decl.attach === 'string' && upload && typeof upload === 'object') {
      partner.attach = decl.attach;
      partner.accept = Array.isArray(upload.types) ? upload.types.filter((t): t is string => typeof t === 'string') : [];
      if (typeof upload.maxBytes === 'number' && upload.maxBytes > 0) partner.maxBytes = upload.maxBytes;
    }
    if (typeof decl.clear === 'string') partner.clear = decl.clear;
    const icon = await talkIcon((m as { scope?: string }).scope ?? 'system', m.name, decl.icon);
    if (icon) partner.icon = icon;
    partners.push(partner);
  }));
  partners.sort((a, b) => a.module.localeCompare(b.module));
  return NextResponse.json({ success: true, partners });
});
