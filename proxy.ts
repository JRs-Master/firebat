import { NextResponse } from 'next/server';
import type { NextRequest } from 'next/server';
import { SESSION_COOKIE_NAME } from './lib/config';

/**
 * Next.js Proxy (Edge Runtime)
 *
 * Edge에서는 SQLite/Vault 접근 불가 — 쿠키 존재 여부만 확인.
 * 실제 토큰 유효성 검증은 API route 내 requireAuth()가 담당.
 *
 * - /admin: 쿠키 없으면 /login 리다이렉트
 * - /login: 쿠키 있으면 /admin 리다이렉트
 * - /api/auth: 로그인 엔드포인트 — 인증 불필요
 * - /api/*: 쿠키 또는 Bearer 토큰 필요 (세부 검증은 route handler에서)
 */
/**
 * A vouched app keeps its own address.
 *
 * `head.trust` takes an app out of the sandbox, and the obvious delivery — redirect `/sixty` to the
 * file it lives in — works but renames the product: the bar would read `/user/pages/sixty/index.html`.
 * An address is part of what a page is, so the app is served AT its slug and only the routing moves.
 *
 * It has to happen here. A rewrite runs before routing, and the page route can only render React or
 * redirect. The lookup is one internal call (`/api/page-entry`), cached per slug for a minute — an
 * app does not become un-vouched between two clicks — and the answer is not a permission: the route
 * that hands over the bytes still runs `gatePage`.
 *
 * ⭐ The app owns the whole subtree, so `/sixty/as-markets` serves the same entry as `/sixty`. That
 * is what lets a vouched app route on the PATH instead of the hash: a deep link and an F5 both land
 * on the app, which then reads `location.pathname`. Hash routing was itself a symptom of the jail —
 * a framed app had no address, so the fragment was the only place its state could live.
 *
 * The subpath is not composed into the target: every route under the app serves its entry, which is
 * the whole convention. The app's own FILES are untouched by this — they keep their real addresses
 * under `/user/pages/<slug>/` and the document's `<base>` points there, so they never come through
 * here (the matcher below excludes anything with a file extension).
 *
 * ⚠️ Two prices, both declared rather than discovered: a page can no longer exist at `<slug>/…`,
 * and a deep link 404s instead of merely looking ugly if this lookup fails — the bare address still
 * fails open, but `/sixty/as-markets` has nowhere else to be served from.
 *
 * ⛔ Fail open. Every path out of here that is not a definite "yes" lets the request continue, and
 * the page route still redirects a vouched app to its file. If this layer goes quiet the app is
 * ugly, not gone.
 */
const ENTRY_TTL_MS = 60_000;
/** Bounded: this now answers for every first path segment on the site, so a crawler walking made-up
 *  ones must not grow the map forever. Dropping the whole thing costs one lookup per live app. */
const ENTRY_CACHE_MAX = 500;
const entryCache = new Map<string, { entry: string | null; at: number }>();
/** `/slug` or `/slug/<route>` — the first segment names the app, the rest is the app's own route. */
const APP_PATH = /^\/([A-Za-z0-9][A-Za-z0-9_-]*)(?:\/.*)?$/;

async function vouchedEntry(request: NextRequest): Promise<string | null> {
  const m = APP_PATH.exec(request.nextUrl.pathname);
  if (!m) return null;
  const slug = m[1];
  const hit = entryCache.get(slug);
  if (hit && Date.now() - hit.at < ENTRY_TTL_MS) return hit.entry;
  try {
    const url = new URL(`/api/page-entry?slug=${encodeURIComponent(slug)}`, request.nextUrl.origin);
    const res = await fetch(url);
    const entry = res.ok ? (((await res.json()) as { entry?: string }).entry ?? null) : null;
    if (entryCache.size >= ENTRY_CACHE_MAX) entryCache.clear();
    entryCache.set(slug, { entry, at: Date.now() });
    return entry;
  } catch {
    // A hiccup is not an answer — do not cache it, and do not let it decide how the page is served.
    return null;
  }
}

export async function proxy(request: NextRequest) {
  const pathname = request.nextUrl.pathname;

  // 쿠키 확인 — SESSION_COOKIE_NAME (firebat_token) 만. 옛 firebat_admin_token=authenticated
  // legacy 폴백 폐기 (2026-05-09) — 쿠키 string 만으로 admin 진입되던 보안 결함.
  const newToken = request.cookies.get(SESSION_COOKIE_NAME);
  const hasCookie = !!newToken?.value;

  // Bearer 토큰 확인
  const hasBearer = !!request.headers.get('authorization')?.startsWith('Bearer ');

  // ── /admin 페이지 보호 ──
  if (pathname.startsWith('/admin')) {
    if (!hasCookie) {
      return NextResponse.redirect(new URL('/login', request.url));
    }
  }

  // ── /login 리다이렉트 ──
  if (pathname.startsWith('/login')) {
    if (hasCookie) {
      return NextResponse.redirect(new URL('/admin', request.url));
    }
  }

  // ── 인증 불필요 엔드포인트 ──
  // /api/auth/* 전체 면제 — login / logout / setup / kakao OAuth / cli 상태 조회 모두 포함
  if (pathname.startsWith('/api/auth')) return NextResponse.next();
  // OG 이미지 — SNS 크롤러(페북·카톡·트위터)가 GET 해야 함. 공개 리소스.
  if (pathname === '/api/og' && request.method === 'GET') return NextResponse.next();
  // 비밀번호 보호 페이지/프로젝트 검증 (비인증 사용자용)
  if (pathname.match(/^\/api\/pages\/[^/]+\/visibility$/) && request.method === 'POST') return NextResponse.next();
  if (pathname === '/api/fs/projects/verify') return NextResponse.next();
  // 공유 대화 공개 읽기 — 공유 링크 받은 사람 인증 없이 접근. POST (생성) 는 인증 필수.
  if (pathname.match(/^\/api\/share\/[^/]+$/) && request.method === 'GET') return NextResponse.next();
  // Health check — 외부 모니터링(UptimeRobot 등)이 토큰 없이 접근. 응답에 민감정보 미노출.
  if (pathname === '/api/health' && request.method === 'GET') return NextResponse.next();
  // 사이트 내 검색 — 사용자 페이지 접근, 토큰 없이 호출. private 페이지는 DB 레벨에서 제외.
  if (pathname === '/api/search' && request.method === 'GET') return NextResponse.next();
  // 발행 페이지 라이브 SSE (S6) — 익명 방문자의 EventSource. admin 쿠키 X. 라우트가 자체
  // 3중 게이트(페이지 public + topic ∈ 그 페이지 spec live 블록 + IP 동시연결 캡)로 검증.
  if (pathname === '/api/page-stream' && request.method === 'GET') return NextResponse.next();
  // 발행 페이지 form 공개 콜백 (#9) — 익명 방문자 제출. admin 쿠키 X. 라우트가 자체 게이트
  // (페이지 public + bindModule ∈ 그 페이지 spec form 블록 + requiresApproval 거부 + IP rate).
  if (pathname === '/api/page-form' && request.method === 'POST') return NextResponse.next();
  // 발행 페이지 앱의 브리지 — 익명 방문자의 앱이 부모 페이지를 통해 호출. admin 쿠키 X.
  // 앱은 opaque origin 이라 자기 신원을 증명할 수단이 없고, 증명하는 쪽은 이 요청을 보내는
  // 페이지다(브라우저가 이미 그 뷰어에 대해 인증한). 라우트가 자체 게이트: gatePage(그 뷰어가
  // 이 페이지를 볼 수 있나) + AppManager(그 페이지가 선언했나 — 저장소·모듈명) +
  // requiresApproval 클래스 전면 거부(page-form 과 같은 함수) + IP rate.
  if (pathname === '/api/page-bridge' && request.method === 'POST') return NextResponse.next();
  // 이 파일의 rewrite 가 스스로 부르는 조회 — 내부 요청이라 쿠키가 없다. 여기 없으면 401 을
  // 받고, 그러면 「신뢰 앱이 아니다」로 읽혀 주소가 파일 경로로 떨어진다(실측 2026-09-14).
  // 답하는 것은 「이 페이지를 어떻게 배달하나」뿐이고, 「누가 볼 수 있나」는 바이트를 내주는
  // 라우트의 gatePage 가 그대로 판정한다 — 권한을 여는 칸이 아니다.
  if (pathname === '/api/page-entry' && request.method === 'GET') return NextResponse.next();
  // Module webhooks (a module's `webhook` declaration — Telegram today): the vendor's server posts with no cookie and no Bearer.
  // The route checks the secret header the module declared and answers 401 itself (app/api/hooks/[module]/route.ts); a module
  // with no declaration has no secret to match. The old /api/telegram/webhook route is gone — this line used to name it, and
  // nothing let /api/hooks/* through, so every update came back 401 before the route ran.
  if (pathname.startsWith('/api/hooks/') && request.method === 'POST') return NextResponse.next();
  // A module's declared public status (`publicStatus` — e.g. a queue's waiting count). The route answers 404 for a module that
  // declared none; the Rust side reuses one answer for a few seconds, so knocking here cannot start processes at will.
  if (pathname.startsWith('/api/module-status/') && request.method === 'GET') return NextResponse.next();
  // 사이트 소유권 인증 파일 — Google/AdSense/Naver/Bing crawler 가 토큰 없이 접근.
  // (next.config.mjs rewrites 로 /:file.txt|html|xml → /api/verifications/:file 라우팅)
  if (pathname.startsWith('/api/verifications/') && request.method === 'GET') return NextResponse.next();
  // Hub endpoints — 외부 사이트 위젯 / 익명 방문자 호출. X-Api-Token + X-Session-Id +
  // allowed_domains 자체 검증. admin 쿠키 X. widget.js (static JS) 도 익명 접근 허용.
  if (pathname.startsWith('/api/hub/')) return NextResponse.next();
  // 클라이언트 로그 수집 — hub 익명 visitor 브라우저 error/warn → 서버 journalctl.
  // 인증 면제 (visitor 인증 없음). size cap + error/warn 만 (route 안 처리).
  if (pathname === '/api/log' && request.method === 'POST') return NextResponse.next();
  // 이미지는 /media/ (api 밖) 로 이전되어 여기서 처리 불필요 — nginx 또는 app/media 라우트가 직접 서빙.

  // ── /api/* — 쿠키 또는 Bearer 없으면 401 ──
  if (pathname.startsWith('/api/')) {
    if (!hasCookie && !hasBearer) {
      return NextResponse.json({ error: 'Authentication required' }, { status: 401 });
    }
  }

  // 모든 user 페이지 응답에 pathname header 추가 — (user)/layout.tsx 가 spec 의
  // head.layoutMode override 결정하기 위해 사용. /admin /api 는 layout 무관해도 영향 0.
  const requestHeaders = new Headers(request.headers);
  requestHeaders.set('x-firebat-pathname', pathname);

  // Vouched app — same URL, different route. Asked last so nothing above changes meaning: the auth
  // redirects and the API allow-list have already had their say.
  const entry = await vouchedEntry(request);
  if (entry) {
    return NextResponse.rewrite(new URL(entry, request.nextUrl.origin),
      { request: { headers: requestHeaders } });
  }
  return NextResponse.next({ request: { headers: requestHeaders } });
}

export const config = {
  // (user) layout 의 page-level override 를 위해 모든 페이지 매칭. _next/static 등은 제외.
  matcher: [
    '/admin/:path*',
    '/login',
    // Every API path except /api/upload/: this proxy keeps at most 10MB of a request body and cuts the rest
    // (Next `proxyClientMaxBodySize`), which would cut every larger upload. That route checks its own signature.
    '/api/((?!upload/).*)',
    // 페이지 라우트 — _next, /static, 파일 확장자 (favicon.ico, *.png 등) 제외
    '/((?!_next/|api/|.*\\.[a-z0-9]+$).*)',
  ],
};
