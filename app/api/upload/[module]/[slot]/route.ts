import { NextRequest } from 'next/server';

/**
 * POST /api/upload/<module>/<slot>?exp=&sig= — a file posted to an address a module handed out
 * (config `upload` + output `_uploadSlots`). The body is the file itself.
 *
 * No login: the signature in the address is the permission, and the Rust side checks it along
 * with expiry, size, type and the optional X-Content-SHA256. This route only carries the bytes.
 * It is outside proxy.ts's matcher on purpose — the proxy buffers at most 10MB of a body and cuts
 * the rest, which would turn every larger video into a hash mismatch.
 */
const TARGET_BASE = process.env.FIREBAT_MCP_BASE_URL || 'http://127.0.0.1:50052';

export async function POST(req: NextRequest, ctx: { params: Promise<{ module: string; slot: string }> }) {
  const { module, slot } = await ctx.params;
  if (!/^[A-Za-z0-9_-]{1,64}$/.test(module) || !/^[A-Za-z0-9_-]{1,64}$/.test(slot)) {
    return Response.json({ success: false, error: 'no such upload address' }, { status: 404 });
  }
  const headers: Record<string, string> = {};
  for (const k of ['content-type', 'x-content-sha256']) {
    const v = req.headers.get(k);
    if (v) headers[k] = v;
  }
  try {
    const upstream = await fetch(`${TARGET_BASE}/upload/${module}/${slot}${req.nextUrl.search}`, {
      method: 'POST',
      headers,
      body: await req.arrayBuffer(),
    });
    return new Response(upstream.body, {
      status: upstream.status,
      headers: { 'content-type': upstream.headers.get('content-type') ?? 'application/json', 'cache-control': 'no-store' },
    });
  } catch {
    return Response.json({ success: false, error: 'upload service unreachable' }, { status: 502 });
  }
}
