import { NextRequest } from 'next/server';

/**
 * GET /api/module-status/<module> — the output of the module's declared `publicStatus` action
 * (e.g. `{"pending": 2}`), for a watcher that cannot hold a key. No login; a module without the
 * declaration answers 404, and the Rust side reuses one answer for a few seconds.
 */
const TARGET_BASE = process.env.FIREBAT_MCP_BASE_URL || 'http://127.0.0.1:50052';

export async function GET(_req: NextRequest, ctx: { params: Promise<{ module: string }> }) {
  const { module } = await ctx.params;
  if (!/^[A-Za-z0-9_-]{1,64}$/.test(module)) {
    return Response.json({ error: 'no public status here' }, { status: 404 });
  }
  try {
    const upstream = await fetch(`${TARGET_BASE}/module-status/${module}`, { cache: 'no-store' });
    return new Response(upstream.body, {
      status: upstream.status,
      headers: { 'content-type': upstream.headers.get('content-type') ?? 'application/json', 'cache-control': 'no-store' },
    });
  } catch {
    return Response.json({ error: 'status unavailable' }, { status: 503 });
  }
}
