/**
 * Firebat System Module: telegram (notification)
 * 텔레그램 봇 메시지·미디어 발송 (단방향, send only).
 *
 * 공식 문서: https://core.telegram.org/bots/api
 *
 * 액션:
 *   send-message   — 텍스트 메시지 (4096자 한도, parseMode 옵션 · replyRoute = 이 메시지의 답장을 받을 액션)
 *   send-photo     — 이미지 + caption
 *   send-document  — 파일 + caption
 *   send-location  — 위도·경도
 *   parse-webhook  — 프레임워크 웹훅 수신부가 호출: 텔레그램 update → {proceed, prompt, replyArgs, route?}
 *   set-webhook / remove-webhook / webhook-info — 텔레그램 서버에 웹훅 등록·해제·상태
 *
 * 준비 (BotFather 흐름):
 *   1) Telegram 에서 @BotFather 검색 → /newbot → 봇 이름·username 입력 → token 발급.
 *   2) Vault 에 user:TELEGRAM_BOT_TOKEN 저장 (어드민 → 설정 → API 키 또는 모듈 설정).
 *   3) 봇한테 /start 보낸 후 https://api.telegram.org/bot<TOKEN>/getUpdates 호출 → result[0].message.chat.id 확인.
 *   4) Vault 에 user:TELEGRAM_CHAT_ID 저장.
 *
 * 양방향 = config `webhook` 선언 + 위 웹훅 액션들. 벤더 모양(어느 헤더, update 파싱, 답장 파라미터)은
 * 전부 이 모듈 것이고, 프레임워크는 /api/hooks/telegram 수신·시크릿 대조·AI 왕복만 한다.
 */

import { readFileSync, writeFileSync, renameSync, mkdirSync } from 'node:fs';

const API_BASE = 'https://api.telegram.org';
const TIMEOUT = 15000;
// How much of the message a reply answers is quoted to the AI.
const QUOTE_MAX = 1000;
// Sent messages whose replies go straight to an action (send-message `replyRoute`). The module runs
// with the Firebat root as its working directory, like every module's data/<name>.
const ROUTES_DIR = 'data/telegram';
const ROUTES_FILE = `${ROUTES_DIR}/reply-routes.json`;
// A notice older than this is no longer answered by its route; the AI answers the reply instead.
const ROUTE_DAYS = 30;
const ROUTES_MAX = 1000;
const NAME = /^[a-z0-9][a-z0-9_-]{0,63}$/;
const PARAM = /^[A-Za-z_][A-Za-z0-9_]{0,63}$/;

let raw = '';
process.stdin.setEncoding('utf-8');
process.stdin.on('data', c => { raw += c; });
process.stdin.on('end', async () => {
  try {
    const { data } = JSON.parse(raw);
    const action = data?.action || 'send-message';

    const token = process.env['TELEGRAM_BOT_TOKEN'];
    const defaultChatId = process.env['TELEGRAM_CHAT_ID'];

    if (!token) return outErr('error.bot_token_missing', {});

    // Webhook family first — none of these speak INTO a chat, so the chatId requirement
    // below does not apply to them.
    switch (action) {
      case 'parse-webhook':      return handleParseWebhook(data);
      case 'set-webhook':        return await handleSetWebhook(token, data);
      case 'remove-webhook':     return await handleRemoveWebhook(token);
      case 'webhook-info':       return await handleWebhookInfo(token);
    }

    const chatId = String(data?.chatId || defaultChatId || '').trim();
    if (!chatId) return outErr('error.chat_id_missing', {});

    switch (action) {
      case 'send-message':       return await handleSendMessage(token, chatId, data);
      case 'send-photo':         return await handleSendPhoto(token, chatId, data);
      case 'send-document':      return await handleSendDocument(token, chatId, data);
      case 'send-location':      return await handleSendLocation(token, chatId, data);
      default:                   return outErr('error.unknown_action', { action: String(action) });
    }
  } catch (err) {
    outErr('error.runtime', { message: err.message || String(err) });
  }
});

// ────────────────────────────────────────────────────────────────────────
//  공통 fetch — timeout + 에러 메시지 정제
// ────────────────────────────────────────────────────────────────────────

async function tgRequest(token, method, payload) {
  const url = `${API_BASE}/bot${token}/${method}`;
  const ctrl = new AbortController();
  const timer = setTimeout(() => ctrl.abort(), TIMEOUT);
  try {
    const res = await fetch(url, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload),
      signal: ctrl.signal,
    });
    const json = await res.json().catch(() => ({}));
    if (!res.ok || !json.ok) {
      if (json.description) return { ok: false, errorKey: 'error.api_description', errorParams: { description: json.description }, status: res.status };
      return { ok: false, errorKey: 'error.api_status', errorParams: { status: String(res.status) }, status: res.status };
    }
    return { ok: true, result: json.result };
  } catch (err) {
    if (err.name === 'AbortError') return { ok: false, errorKey: 'error.timeout', errorParams: { seconds: String(TIMEOUT / 1000) } };
    return { ok: false, errorKey: 'error.runtime', errorParams: { message: err.message || String(err) } };
  } finally {
    clearTimeout(timer);
  }
}

// ────────────────────────────────────────────────────────────────────────
//  Action 핸들러
// ────────────────────────────────────────────────────────────────────────

async function handleSendMessage(token, chatId, data) {
  const text = (data?.text ?? '').trim();
  if (!text) return outErr('error.text_empty', {});
  const payload = {
    chat_id: chatId,
    text,
    disable_notification: !!data.disableNotification,
  };
  if (data.parseMode) payload.parse_mode = data.parseMode;
  const route = data.replyRoute == null ? null : replyRoute(data.replyRoute);
  if (data.replyRoute != null && !route) return outErr('error.reply_route_invalid', {});
  const r = await tgRequest(token, 'sendMessage', payload);
  if (!r.ok) return outErr(r.errorKey, r.errorParams);
  const messageId = r.result?.message_id;
  if (route && messageId != null) rememberRoute(chatId, messageId, route);
  return out(true, null, { messageId });
}

/** `{module, action, param}` — the action a reply to this message is handed to, the reply's text as `param`. */
function replyRoute(v) {
  if (!v || typeof v !== 'object' || Array.isArray(v)) return null;
  const module = String(v.module || '').trim();
  const action = String(v.action || '').trim();
  const param = String(v.param || '').trim();
  return NAME.test(module) && NAME.test(action) && PARAM.test(param) ? { module, action, param } : null;
}

function loadRoutes() {
  try {
    const v = JSON.parse(readFileSync(ROUTES_FILE, 'utf-8'));
    return v && typeof v === 'object' && !Array.isArray(v) ? v : {};
  } catch {
    return {};
  }
}

function rememberRoute(chatId, messageId, route) {
  const now = Date.now();
  const kept = Object.entries(loadRoutes())
    .filter(([, r]) => r && now - Number(r.at || 0) < ROUTE_DAYS * 86400000)
    .sort((a, b) => Number(b[1].at) - Number(a[1].at))
    .slice(0, ROUTES_MAX - 1);
  const routes = Object.fromEntries([[`${chatId}:${messageId}`, { ...route, at: now }], ...kept]);
  try {
    mkdirSync(ROUTES_DIR, { recursive: true });
    // Write beside and rename — a webhook may read the file while a schedule writes it.
    const tmp = `${ROUTES_FILE}.${process.pid}.tmp`;
    writeFileSync(tmp, JSON.stringify(routes));
    renameSync(tmp, ROUTES_FILE);
  } catch {
    // The message went out; without the route its reply is answered by the AI as before.
  }
}

/** The route recorded for the message this one replies to, with the reply's text as its argument. */
function routeFor(chatId, replied, text) {
  const id = replied?.message_id;
  if (id == null) return null;
  const r = loadRoutes()[`${chatId}:${id}`];
  if (!r || Date.now() - Number(r.at || 0) >= ROUTE_DAYS * 86400000) return null;
  const route = replyRoute(r);
  return route ? { module: route.module, action: route.action, args: { [route.param]: text } } : null;
}

async function handleSendPhoto(token, chatId, data) {
  const photo = (data?.photoUrl ?? '').trim();
  if (!photo) return outErr('error.photo_url_empty', {});
  const payload = {
    chat_id: chatId,
    photo,
    disable_notification: !!data.disableNotification,
  };
  if (data.text) payload.caption = data.text;
  if (data.parseMode) payload.parse_mode = data.parseMode;
  const r = await tgRequest(token, 'sendPhoto', payload);
  return r.ok ? out(true, null, { messageId: r.result?.message_id }) : outErr(r.errorKey, r.errorParams);
}

async function handleSendDocument(token, chatId, data) {
  const doc = (data?.documentUrl ?? '').trim();
  if (!doc) return outErr('error.document_url_empty', {});
  const payload = {
    chat_id: chatId,
    document: doc,
    disable_notification: !!data.disableNotification,
  };
  if (data.text) payload.caption = data.text;
  if (data.parseMode) payload.parse_mode = data.parseMode;
  const r = await tgRequest(token, 'sendDocument', payload);
  return r.ok ? out(true, null, { messageId: r.result?.message_id }) : outErr(r.errorKey, r.errorParams);
}

async function handleSendLocation(token, chatId, data) {
  if (typeof data?.latitude !== 'number' || typeof data?.longitude !== 'number') {
    return outErr('error.lat_lon_number_required', {});
  }
  const payload = {
    chat_id: chatId,
    latitude: data.latitude,
    longitude: data.longitude,
    disable_notification: !!data.disableNotification,
  };
  const r = await tgRequest(token, 'sendLocation', payload);
  return r.ok ? out(true, null, { messageId: r.result?.message_id }) : outErr(r.errorKey, r.errorParams);
}

// ────────────────────────────────────────────────────────────────────────
//  Webhook 핸들러 — 벤더 모양은 전부 여기(모듈)에 산다
// ────────────────────────────────────────────────────────────────────────

/** 프레임워크가 /api/hooks/telegram 수신분을 넘겨 부른다. 텔레그램 update 를
 *  {proceed, prompt, replyArgs} 로 증류 — 누가 주인인지도 여기서 판정한다.
 *  주인 = TELEGRAM_OWNER_IDS 콤마 목록 **명시만** — 폴백 없음, 미설정 = 아무도 아님
 *  (부재는 동의가 아니다). */
function handleParseWebhook(data) {
  const payload = data?.payload || {};
  const msg = payload.message;
  if (!msg) return out(true, null, { proceed: false, note: 'not a message update' });
  const fromId = String(msg.from?.id ?? '').trim();
  const chatId = String(msg.chat?.id ?? '').trim();
  if (!fromId || !chatId) return out(true, null, { proceed: false, note: 'no sender/chat id' });
  const owners = String(process.env['TELEGRAM_OWNER_IDS'] || '')
    .split(',').map(s => s.trim()).filter(Boolean);
  if (owners.length === 0) {
    return out(true, null, { proceed: false, note: 'TELEGRAM_OWNER_IDS unset — nobody is authorized' });
  }
  if (!owners.includes(fromId)) {
    return out(true, null, { proceed: false, note: 'sender not in TELEGRAM_OWNER_IDS' });
  }
  const text = String(msg.text || '').trim();
  if (!text) return out(true, null, { proceed: false, note: 'no text (sticker/photo/etc.)' });
  // A reply is about the message it answers, which may be one the AI never saw (a notice a schedule sent):
  // that message goes along as a quote.
  const quoted = String(msg.reply_to_message?.text || msg.reply_to_message?.caption || '').trim().slice(0, QUOTE_MAX);
  const prompt = quoted ? `${quoted.split('\n').map(l => `> ${l}`).join('\n')}\n\n${text}` : text;
  // A reply to a message that named the action answering it goes there without an AI turn; the prompt
  // stays for when that action fails.
  const route = routeFor(chatId, msg.reply_to_message, text);
  return out(true, null, { proceed: true, prompt, replyArgs: { chatId }, ...(route ? { route } : {}) });
}

/** 텔레그램 서버에 이 인스턴스의 수신 URL 등록. secret 은 선언된 TELEGRAM_WEBHOOK_SECRET —
 *  프레임워크가 첫 실행 때 발급해 env 로 준다. url 은 공개 도메인의 /api/hooks/telegram. */
async function handleSetWebhook(token, data) {
  const url = String(data?.url || '').trim();
  if (!url) return out(false, 'url 이 필요합니다 — https://<도메인>/api/hooks/telegram');
  const secret = process.env['TELEGRAM_WEBHOOK_SECRET'];
  if (!secret) return out(false, 'TELEGRAM_WEBHOOK_SECRET 이 비어 있습니다 — 프레임워크가 아직 발급 전이면 이 호출을 한 번 더 하세요.');
  // ip_address: Telegram posts to this IP without resolving the host — its resolver could not resolve firebat.co.kr
  // (2026-11-28, 「Failed to resolve host」 while every public resolver answered). TLS still checks the host's certificate.
  const ip = String(data?.ipAddress || '').trim();
  if (ip && !/^\d{1,3}(\.\d{1,3}){3}$/.test(ip)) return out(false, 'ipAddress 는 IPv4 주소입니다 — 예: 158.247.202.96');
  const r = await tgRequest(token, 'setWebhook', {
    url,
    secret_token: secret,
    drop_pending_updates: true,
    ...(ip ? { ip_address: ip } : {}),
  });
  return r.ok ? out(true, null, { registered: url }) : outErr(r.errorKey, r.errorParams);
}

async function handleRemoveWebhook(token) {
  const r = await tgRequest(token, 'deleteWebhook', {});
  return r.ok ? out(true, null, { removed: true }) : outErr(r.errorKey, r.errorParams);
}

async function handleWebhookInfo(token) {
  const r = await tgRequest(token, 'getWebhookInfo', {});
  if (!r.ok) return outErr(r.errorKey, r.errorParams);
  const info = r.result || {};
  const owners = String(process.env['TELEGRAM_OWNER_IDS'] || '')
    .split(',').map(s => s.trim()).filter(Boolean);
  // The settings screen's contract: active/url/configured/ownerCount.
  return out(true, null, {
    ...info,
    active: !!info.url,
    configured: true,
    ownerCount: owners.length,
  });
}

// ────────────────────────────────────────────────────────────────────────
//  Output (Firebat ModuleOutput 규격)
// ────────────────────────────────────────────────────────────────────────

function out(success, error, data = null) {
  const result = success ? { success, data } : { success, error };
  process.stdout.write(JSON.stringify(result));
}

/** i18n 에러 응답 — errorKey + errorParams. resolve_sysmod_error 가 module.telegram.{key} 로 변환. */
function outErr(key, params) {
  const r = { success: false, errorKey: key };
  if (params && Object.keys(params).length > 0) r.errorParams = params;
  process.stdout.write(JSON.stringify(r));
}
