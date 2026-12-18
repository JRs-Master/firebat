import { NextResponse } from 'next/server';
import { withAuth } from '../../../../../lib/with-api-error';
import { listSystem, listUser, getConfig } from '../../../../../lib/api-gen/module';

type Partner = {
  module: string;
  send: string;
  read: string;
  label: unknown;
  /** Action that hands out upload addresses for files the owner sends (`_uploadSlots`). */
  attach?: string;
  /** What the module's `upload` declaration takes — the picker offers these, nothing else. */
  accept?: string[];
  maxBytes?: number;
};

/** GET /api/settings/modules/talk-partners — which modules the owner can talk with directly.
 *
 *  Derived from declarations: an enabled module whose config declares
 *  `talk: { send, read, attach?, label? }` is a conversation partner — `send` takes
 *  `{text, files?}`, `read` returns the thread, `attach` returns upload addresses (its `upload`
 *  declaration sets the types and size). The chat screen pins one row per partner above the
 *  conversations. */
export const GET = withAuth(async () => {
  const [sys, usr] = await Promise.all([listSystem(), listUser()]);
  const mods = [...(sys.ok ? sys.data : []), ...(usr.ok ? usr.data : [])]
    .filter((m) => (m as { enabled?: boolean }).enabled);
  const partners: Partner[] = [];
  await Promise.all(mods.map(async (m) => {
    const cfg = await getConfig({ name: m.name });
    if (!cfg.ok || !cfg.data || typeof cfg.data !== 'object') return;
    const config = cfg.data as { talk?: unknown; upload?: unknown };
    const decl = config.talk as { send?: unknown; read?: unknown; attach?: unknown; label?: unknown } | undefined;
    if (!decl || typeof decl.send !== 'string' || typeof decl.read !== 'string') return;
    if (partners.some((p) => p.module === m.name)) return;
    const partner: Partner = { module: m.name, send: decl.send, read: decl.read, label: decl.label ?? null };
    const upload = config.upload as { types?: unknown; maxBytes?: unknown } | undefined;
    if (typeof decl.attach === 'string' && upload && typeof upload === 'object') {
      partner.attach = decl.attach;
      partner.accept = Array.isArray(upload.types) ? upload.types.filter((t): t is string => typeof t === 'string') : [];
      if (typeof upload.maxBytes === 'number' && upload.maxBytes > 0) partner.maxBytes = upload.maxBytes;
    }
    partners.push(partner);
  }));
  partners.sort((a, b) => a.module.localeCompare(b.module));
  return NextResponse.json({ success: true, partners });
});
