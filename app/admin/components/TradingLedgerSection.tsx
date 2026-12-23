'use client';

/**
 * Autotrade ledger viewer — positions, decisions, orders, fills, universe, events.
 *
 * The module already answers all of this (`report`); until now the only way to read it was to open
 * the sqlite on the server, which is what everyone actually did. The four tables are the four
 * questions asked while a cycle is live: what do we hold, what is outstanding, what actually
 * happened, and what did the engine refuse.
 *
 * Two ledgers, one at a time. Paper and live are separate files on purpose — a paper fill in the
 * live book breaks the reconciliation invariant — so the store is named rather than merged.
 */

import { useCallback, useEffect, useState } from 'react';
import { Loader2, RefreshCw, AlertTriangle } from 'lucide-react';
import { apiPost } from '../../../lib/api-fetch';
import { useAdminTimezone, formatInTz } from '../hooks/use-admin-timezone';
import { ScreenActionDialog, type ScreenActionSpec } from './ScreenActionDialog';
import { logger } from '../../../lib/util/logger';

type Row = Record<string, any>;

interface Report {
  mode?: string;
  store?: string;
  /** The one switch as the engine reads it: on / pauseEntries / off. */
  state?: string;
  /** The bucket for holdings no strategy owns — hand trades, lost order numbers. */
  unassigned?: Row[];
  tripped?: boolean;
  /** Currencies whose daily loss limit is currently reached. Separate from `tripped`: this one
   *  stops new buys in that currency only, exits keep running, and it lifts itself when the day's
   *  realised result comes back inside the limit. */
  haltedCurrencies?: string[];
  positions?: Row[];
  orders?: Row[];
  ledger?: Row[];
  events?: Row[];
  /** What each pass decided about each trade and why, the passes that ordered nothing included.
   *  Newest first and `limit` rows per trade, so an hourly trade is not crowded out by a
   *  five-minute one. A decision that became orders carries `orders` — where each one is now
   *  ({stage, text}), read from the order book when the report is asked for. */
  decisions?: Row[];
  transfers?: Row[];
  /** The screen, from the universe store — a different database, so it is fetched and shown
   *  separately rather than merged into the trading events. */
  watchlists?: Record<string, Row[]>;
  screenEvents?: Row[];
  /** Realised profit as the ledger states it. Carried inside `report`, so reading it costs no
   *  extra call and no broker query. */
  pnl?: {
    /** Per currency, and never summed across them — adding won to dollars needs a rate the module
     *  does not have. `?` is the bucket for rows whose currency could not be told. */
    currencies?: string[];
    byCurrency?: Record<string, {
      realizedToday?: number;
      realizedTotal?: number;
      sold?: { today?: Leg; total?: Leg };
      transferred?: { today?: Leg; total?: Leg };
    }>;
    byStrategy?: Row[];
    held?: Row[];
    unrealized?: Record<string, { total?: number | null; priced?: number; unpriced?: string[] }>;
  };
}

interface Leg { pnl?: number; fee?: number; tax?: number; count?: number }

// Timestamps render in the configured zone (`use-admin-timezone`) — the same zone the inputs
// resolve against — not the browser's. `when` is created inside the component with that zone.

/** Quantities run from eight-decimal coins to whole shares, so significant digits, not fixed. */
function num(v: any, max = 8): string {
  const n = Number(v);
  if (!Number.isFinite(n)) return '—';
  if (n !== 0 && Math.abs(n) < 1) return String(Number(n.toPrecision(4)));
  return n.toLocaleString(undefined, { maximumFractionDigits: Math.min(max, 2) });
}

/** Signed, because the sign is the whole point. Won rounds to units; a dollar or a coin does not. */
function money(v: any, currency?: string): string {
  const n = Number(v);
  if (!Number.isFinite(n)) return '—';
  const whole = !currency || currency === 'KRW';
  const s = (!whole || (Math.abs(n) < 1 && n !== 0))
    ? String(Number(n.toPrecision(6)))
    : Math.round(n).toLocaleString();
  return n > 0 ? `+${s}` : s;
}

/** What a currency is called on screen. `?` is the ledger's own name for "could not be told". */
function curLabel(cur: string): string {
  return cur === '?' ? '통화 미확인' : cur;
}

/** Korean market convention: a gain is red and a loss is blue — the opposite of the western default,
 *  and the direction every domestic broker screen uses. Grey for a flat number; a zero is not a good
 *  day. */
function tone(v: any): string {
  const n = Number(v);
  if (!Number.isFinite(n) || n === 0) return 'text-slate-500';
  return n > 0 ? 'text-rose-600' : 'text-blue-600';
}

/** The verdict a pass reached, as the screen says it. The two sides keep the Korean market colours
 *  (buy red, sell blue); amber is a decision a gate stopped; a hold is quiet, because most passes
 *  are holds. */
const VERDICT: Record<string, { label: string; cls: string }> = {
  buy: { label: '매수', cls: 'bg-rose-50 text-rose-700' },
  sell: { label: '매도', cls: 'bg-blue-50 text-blue-700' },
  hold: { label: '유지', cls: 'bg-slate-100 text-slate-600' },
  blocked: { label: '막힘', cls: 'bg-amber-50 text-amber-700' },
  error: { label: '오류', cls: 'bg-slate-700 text-white' },
};

function Verdict({ v }: { v: string }) {
  const m = VERDICT[v] ?? { label: v, cls: 'bg-slate-100 text-slate-600' };
  return <span className={`inline-block rounded px-1.5 py-0.5 font-bold ${m.cls}`}>{m.label}</span>;
}

/** Where an order is now. Filled is the trade done; pending is still out at the venue; refused and
 *  unconfirmed need a look; the rest ended without a trade. */
const STAGE_TONE: Record<string, string> = {
  filled: 'bg-emerald-50 text-emerald-700',
  partial: 'bg-amber-50 text-amber-700',
  pending: 'bg-blue-50 text-blue-700',
  canceled: 'bg-slate-100 text-slate-600',
  void: 'bg-slate-100 text-slate-500',
  missing: 'bg-slate-100 text-slate-500',
  rejected: 'bg-rose-50 text-rose-700',
  unknown: 'bg-rose-50 text-rose-700',
};

function hasOrders(r: Row): boolean {
  return Array.isArray(r.orders) && r.orders.length > 0;
}

/** The orders a decision became, each as the sentence the module wrote for where it is now. */
function Outcome({ row }: { row: Row }) {
  if (!hasOrders(row)) return <span className="text-slate-300">—</span>;
  return (
    <span className="flex min-w-[12rem] max-w-[24rem] flex-col gap-0.5 whitespace-normal">
      {(row.orders as Row[]).map((o, i) => (
        <span key={i}
          className={`self-start rounded px-1.5 py-0.5 font-bold ${STAGE_TONE[String(o.stage)] ?? 'bg-slate-100 text-slate-600'}`}>
          {String(o.text ?? o.stage ?? '')}
        </span>
      ))}
    </span>
  );
}

/** Return against the average, signed — the sign is what the reader is looking for. */
function pct(v: any): string {
  const n = Number(v);
  if (v == null || !Number.isFinite(n)) return '—';
  return `${n > 0 ? '+' : ''}${n.toFixed(2)}%`;
}

const STATE_TONE: Record<string, string> = {
  filled: 'bg-emerald-50 text-emerald-700',
  partial: 'bg-amber-50 text-amber-700',
  acked: 'bg-blue-50 text-blue-700',
  sent: 'bg-blue-50 text-blue-700',
  canceling: 'bg-slate-100 text-slate-600',
  canceled: 'bg-slate-100 text-slate-500',
  unknown: 'bg-rose-50 text-rose-700',
  void: 'bg-slate-100 text-slate-400 line-through',
};

function Table({ head, rows, empty, maxH }: {
  head: string[];
  rows: (string | number)[][];
  empty: string;
  /** Tall lists scroll in place — a hundred orders should not push the tabs off the screen. */
  maxH?: string;
}) {
  if (!rows.length) return <p className="px-1 py-3 text-[11px] text-slate-400 italic">{empty}</p>;
  return (
    // Wide on a phone, and long everywhere: the table scrolls inside its own box in both
    // directions rather than moving the page. `scrollbar-thin` because without it these are the
    // only bars on the screen drawn by the browser's own chrome, and they read as heavier than
    // every other scroll in the app.
    <div
      className={`overflow-x-auto overflow-y-auto scrollbar-thin rounded-lg border border-slate-200 ${maxH ?? ''}`}
    >
      <table className="w-full text-[11px] whitespace-nowrap">
        <thead>
          <tr className="bg-slate-50 text-slate-500 sticky top-0 z-10">
            {head.map(h => <th key={h} className="px-2 py-1.5 text-left font-bold">{h}</th>)}
          </tr>
        </thead>
        <tbody>
          {rows.map((r, i) => (
            <tr key={i} className="border-t border-slate-100">
              {r.map((c, j) => (
                <td key={j} className="px-2 py-1.5 text-slate-700 align-top">{c}</td>
              ))}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

function Badge({ text }: { text: string }) {
  return (
    <span className={`inline-block rounded px-1.5 py-0.5 font-bold ${STATE_TONE[text] ?? 'bg-slate-100 text-slate-600'}`}>
      {text}
    </span>
  );
}

/** A row's own action button — small, and red only when a real order is behind it. */
function RowAction({
  label, onClick, danger,
}: { label: string; onClick: () => void; danger?: boolean }) {
  return (
    <button
      onClick={onClick}
      className={`rounded-md px-2 py-0.5 text-[11px] font-bold transition-colors ${
        danger
          ? 'bg-rose-50 text-rose-700 hover:bg-rose-100'
          : 'bg-slate-100 text-slate-600 hover:bg-slate-200'
      }`}
    >
      {label}
    </button>
  );
}

export function TradingLedgerSection({ moduleName }: { moduleName: string }) {
  const adminTz = useAdminTimezone();
  const when = (ms: any) => formatInTz(Number(ms), adminTz);
  const [store, setStore] = useState<'live' | 'dryrun'>('live');
  const [data, setData] = useState<Report | null>(null);
  const [loading, setLoading] = useState(false);
  // The screen is where these decisions are made (module `uiOnly`), so the dialog lives here.
  const [pending, setPending] = useState<ScreenActionSpec | null>(null);

  const load = useCallback(async () => {
    setLoading(true);
    try {
      const res = await apiPost<{ success: boolean; data?: Report }>(
        '/api/module/run',
        { module: moduleName, data: { action: 'report', store, limit: 100 } },
        { category: 'system-module' },
      );
      setData(res.success ? (res.data ?? null) : null);
    } catch (e) {
      logger.debug('system-module', '장부를 불러오지 못했습니다', { error: e });
      setData(null);
    } finally {
      setLoading(false);
    }
  }, [moduleName, store]);
  useEffect(() => { load(); }, [load]);

  // Two different questions that happened to share a table. `strategy_position` keeps a row for
  // anything ever traded, so a sold-out strategy sits there with qty 0 holding the profit it made —
  // and the section called it a position. What is held and what was earned are separate sections now.
  const listed = (data?.positions ?? []).filter(p => Number(p.qty) !== 0 || Number(p.realized_pnl) !== 0);
  const holdings = listed.filter(p => Number(p.qty) !== 0);
  const closed = listed.filter(p => Number(p.qty) === 0);
  const pnl = data?.pnl;
  const orders = data?.orders ?? [];
  const ledger = data?.ledger ?? [];
  const events = data?.events ?? [];
  const decisions = data?.decisions ?? [];
  const watchlists = Object.entries(data?.watchlists ?? {});
  const screened: Row[] = watchlists.flatMap(([trade, rows]) =>
    (rows ?? []).map(r => ({ ...r, trade })));
  const screenEvents = data?.screenEvents ?? [];
  // Whether a confirmation here sends an order to an exchange. The paper book never does; the
  // live book does unless the module is running in ledger mode. Mock accounts still count as
  // real orders — they reach the broker, which is the part a person needs warned about.
  const realOrders = store === 'live' && data?.mode !== 'ledger' && data?.mode !== 'dryrun';
  const strategyIds = Array.from(new Set((data?.positions ?? [])
    .map(p => String(p.strategy_id ?? ''))
    .filter(Boolean)));
  const scope = (p: Row) => [p.broker, p.account].filter(Boolean).join('/') || '-';

  return (
    // `min-w-0` on the column and on each section, or the tables never scroll: a flex item's
    // `min-width` defaults to `auto`, so the box grows to fit the widest row instead of letting
    // `overflow-x-auto` do its job, and the whole panel is what ends up cut off. The event detail
    // column is the one that reaches — it carries up to 200 characters of JSON on one nowrap line.
    <div className="flex min-w-0 flex-col gap-3">
      <div className="flex items-center justify-between gap-2 flex-wrap">
        <div className="flex items-center gap-1">
          {(['live', 'dryrun'] as const).map(s => (
            <button
              key={s}
              onClick={() => setStore(s)}
              className={`rounded-md px-2.5 py-1 text-[11px] font-bold transition-colors ${
                store === s ? 'bg-blue-600 text-white' : 'bg-slate-100 text-slate-600 hover:bg-slate-200'
              }`}
            >
              {s === 'live' ? '실거래·모의' : '장부거래'}
            </button>
          ))}
          {data?.mode && (
            <span className="ml-1 text-[10px] text-slate-400">현재 모드 {data.mode}</span>
          )}
        </div>
        <button
          onClick={load}
          disabled={loading}
          className="flex items-center gap-1 rounded-md px-2 py-1 text-[11px] font-bold text-slate-500 hover:bg-slate-100 disabled:opacity-50"
        >
          {loading ? <Loader2 size={11} className="animate-spin" /> : <RefreshCw size={11} />} 새로고침
        </button>
      </div>

      {/* The switchboard, before the numbers: which state the machine is in, in one glance.
          The emergency-toggle confusion of 2026-08-05 was exactly this being spread over three
          places — a toggle, a kv flag and an event log — with no one surface saying the verdict. */}
      {data && (
        <div className="flex flex-wrap items-center gap-1.5 text-[11px]">
          <span className={`rounded-md px-2 py-0.5 font-bold ${
            data.state === 'off' ? 'bg-rose-100 text-rose-700'
              : data.state === 'pauseEntries' ? 'bg-amber-100 text-amber-700'
                : 'bg-emerald-100 text-emerald-700'}`}>
            {data.state === 'off' ? '모두 중지'
              : data.state === 'pauseEntries' ? '신규 매수 중지' : '가동 중'}
          </span>
          {(data.unassigned?.length ?? 0) > 0 && (
            <span className="rounded-md bg-amber-50 px-2 py-0.5 font-bold text-amber-700">
              미배정 {data.unassigned!.length}건
            </span>
          )}
          {(data.positions ?? []).some(p => p.state === 'degraded' && Number(p.qty) !== 0) && (
            <span className="rounded-md bg-rose-50 px-2 py-0.5 font-bold text-rose-700">
              degraded {(data.positions ?? []).filter(p => p.state === 'degraded' && Number(p.qty) !== 0).length}건
            </span>
          )}
          {!!data.events?.length && (
            <span className="text-slate-400">마지막 활동 {when(data.events[0]?.ts_ms)}</span>
          )}
        </div>
      )}

      {/* Needs a person: the rows nobody else will resolve. Everything here was findable only by
          opening the sqlite on the server until now. */}
      {data && (() => {
        const degraded = (data.positions ?? []).filter(p => p.state === 'degraded' && Number(p.qty) !== 0);
        const unassigned = data.unassigned ?? [];
        const dayAgo = Date.now() - 86400000;
        const worries = (data.events ?? []).filter(e =>
          ['refused', 'unknown_strategy', 'order_unknown', 'write_off'].includes(String(e.kind))
          && Number(e.ts_ms) >= dayAgo);
        if (!degraded.length && !unassigned.length && !worries.length) return null;
        return (
          <div className="rounded-lg border border-amber-200 bg-amber-50/60 px-2.5 py-2 text-[11px] text-slate-700">
            <div className="mb-1 font-bold text-amber-700">주의 필요</div>
            <ul className="space-y-0.5">
              {unassigned.map((r, i) => (
                <li key={`u${i}`} className="flex flex-wrap items-center gap-1.5">
                  <span>미배정 {r.symbol} {num(r.qty)} ({r.broker}/{r.account || '-'})</span>
                  <RowAction
                    label="전략에 배정"
                    onClick={() => setPending({
                      module: moduleName,
                      action: 'resolve_unassigned',
                      title: '전략이 정해지지 않은 수량을 배정합니다',
                      facts: [
                        `종목 ${r.symbol} · 수량 ${num(r.qty)}`,
                        `계좌 ${r.broker}/${r.account || '-'}`,
                      ],
                      consequence: '장부에 배정 기록이 추가됩니다. 주문은 내지 않습니다.',
                      args: { symbol: r.symbol, broker: r.broker, account: r.account, store },
                      fields: [{
                        name: 'strategyId',
                        label: '배정할 전략 ID',
                        required: true,
                        options: strategyIds,
                        placeholder: '예: up-btc',
                      }],
                      confirmLabel: '배정',
                    })}
                  />
                </li>
              ))}
              {degraded.map((p, i) => (
                <li key={`d${i}`} className="flex flex-wrap items-center gap-1.5">
                  <span>
                    {p.strategy_id} · {p.symbol} {num(p.qty)} — 증권사의 실제 보유 수량이 더 적습니다.
                  </span>
                  <RowAction
                    label="장부 수량 정정"
                    onClick={() => setPending({
                      module: moduleName,
                      action: 'write_off',
                      title: '장부 수량을 실제 보유 수량에 맞춥니다',
                      facts: [
                        `전략 ${p.strategy_id} · 종목 ${p.symbol}`,
                        `장부 수량 ${num(p.qty)} · 평균 단가 ${num(p.avg_price)}`,
                        `계좌 ${scope(p)}`,
                      ],
                      consequence:
                        '장부에 정정 기록이 추가됩니다. 평균 단가로 정정하면 손익은 생기지 않습니다. 주문은 내지 않습니다.',
                      args: {
                        strategyId: p.strategy_id, symbol: p.symbol,
                        broker: p.broker, account: p.account, store,
                      },
                      fields: [{
                        name: 'reason',
                        label: '사유 (장부에 기록됩니다)',
                        required: true,
                        placeholder: '예: 중복 기록 정정',
                      }],
                      confirmLabel: '정정',
                    })}
                  />
                </li>
              ))}
              {worries.slice(0, 5).map((e, i) => (
                <li key={`w${i}`}>
                  {when(e.ts_ms)} {String(e.kind)} {e.strategy_id ? `· ${e.strategy_id}` : ''}{' '}
                  {String(e.detail ?? '').slice(0, 80)}
                </li>
              ))}
            </ul>
          </div>
        );
      })()}

      {/* Two halts with different consequences, so they are two banners. Saying "trading is
          stopped — loss limit or ledger mismatch, go find out which" made the reader do the
          triage, and it was wrong besides: a loss halt does not stop selling and does not need
          anybody to clear it. */}
      {data?.tripped && (
        <div className="flex items-start gap-1.5 rounded-lg bg-rose-50 px-2.5 py-2 text-[11px] text-rose-700">
          <AlertTriangle size={12} className="mt-0.5 flex-shrink-0" />
          <span>
            매매가 중지되어 있습니다. 장부와 실제 잔고가 다르거나 직접 중지한 상태입니다.
            아래 이벤트에서 사유를 확인한 뒤 설정에서 다시 시작해 주세요.
          </span>
        </div>
      )}
      {(data?.haltedCurrencies?.length ?? 0) > 0 && (
        <div className="flex items-start gap-1.5 rounded-lg bg-amber-50 px-2.5 py-2 text-[11px] text-amber-700">
          <AlertTriangle size={12} className="mt-0.5 flex-shrink-0" />
          <span>
            {data!.haltedCurrencies!.join(' · ')} 의 하루 손실 한도에 닿아 <b>해당 통화의 신규 매수만</b>{' '}
            중지했습니다. 손절과 익절, 다른 통화의 매매는 계속하며, 실현 손익이 한도 안으로 돌아오면{' '}
            <b>자동으로 다시 시작합니다</b> — 따로 해제하지 않아도 됩니다.
          </span>
        </div>
      )}

      {/* The number the whole thing is for. It was computed nowhere and shown nowhere: the ledger
          had every row needed and the only consumer of a realised total was the daily loss limit,
          which asks whether to stop. Fees and taxes sit beside the gain rather than inside it —
          "made 2,080" and "made 2,080 after paying 240" are different sentences. */}
      {/* One line per currency, never a grand total. Won and dollars were being added into a single
          figure — a US round trip that lost $14 and a domestic one that made 1,300 won came out as
          1,286 of nothing. */}
      {pnl && (pnl.currencies ?? []).map(cur => {
        const slot = pnl.byCurrency?.[cur] ?? {};
        const un = pnl.unrealized?.[cur];
        return (
          <div key={cur} className="space-y-1">
            <div className="text-[10px] font-bold text-slate-400">{curLabel(cur)}</div>
            <div className="grid grid-cols-2 gap-2 sm:grid-cols-4">
              {([
                ['오늘 실현', slot.realizedToday, slot.sold?.today],
                ['누적 실현', slot.realizedTotal, slot.sold?.total],
              ] as const).map(([label, value, leg]) => (
                <div key={label} className="rounded-lg border border-slate-200 px-2.5 py-2">
                  <div className="text-[10px] font-bold text-slate-400">{label}</div>
                  <div className={`text-sm font-bold ${tone(value)}`}>{money(value, cur)}</div>
                  <div className="text-[10px] text-slate-400">
                    {leg?.count
                      ? `${leg.count}회 · 비용 ${money(-((leg.fee ?? 0) + (leg.tax ?? 0)), cur)}`
                      : '거래 없음'}
                  </div>
                </div>
              ))}
              <div className="rounded-lg border border-slate-200 px-2.5 py-2">
                <div className="text-[10px] font-bold text-slate-400">평가손익</div>
                {/* Null on purpose when any holding has no price. A partial sum reads as the whole. */}
                <div className={`text-sm font-bold ${
                  un?.total == null ? 'text-slate-400' : tone(un.total)}`}>
                  {un?.total == null ? '가격 없음' : money(un.total, cur)}
                </div>
                <div className="text-[10px] text-slate-400">
                  {un?.unpriced?.length
                    ? `${un.unpriced.length}종목 시세 없음`
                    : `${un?.priced ?? 0}종목`}
                </div>
              </div>
              {/* Shown only when it happened, because a transfer is rare and an always-zero box
                  beside the profit invites adding the two. */}
              {!!slot.transferred?.total?.count && (
                <div className="rounded-lg border border-slate-200 px-2.5 py-2">
                  <div className="text-[10px] font-bold text-slate-400">내부이전</div>
                  <div className={`text-sm font-bold ${tone(slot.transferred.total.pnl)}`}>
                    {money(slot.transferred.total.pnl, cur)}
                  </div>
                  <div className="text-[10px] text-slate-400">매도가 아니므로 합산하지 않음</div>
                </div>
              )}
            </div>
          </div>
        );
      })}

      {/* 실현손익 두 칸으로 나눈 이유 — `realized_pnl` 은 그 전략·종목의 생애 누적이라 리셋되지
          않는다. 보유 행에 한 칸만 있으면 **끝난 왕복의 손익이 새로 산 주식에 붙어 보인다**(META 가
          3주 왕복으로 −3.57 을 내고 끝난 35분 뒤, 새로 산 3주 옆에 그대로 앉아 있었다). 지금 들고
          있는 것에 대한 답은 '이번 구간' 쪽이다. */}
      <Section title="보유" count={holdings.length}>
        <Table
          head={['전략', '종목', '수량', '평균 단가', '이번 구간', '누적 실현', '상태', '']}
          empty="보유 중인 포지션이 없습니다."
          rows={holdings.map(p => [
            String(p.strategy_id ?? ''),
            String(p.symbol ?? ''),
            num(p.qty),
            num(p.avg_price),
            <span key="o" className={tone(p.realized_open)}>
              {p.realized_open == null ? '—' : money(p.realized_open, String(p.currency ?? ''))}
            </span> as any,
            <span key="r" className={tone(p.realized_pnl)}>
              {money(p.realized_pnl, String(p.currency ?? ""))}
            </span> as any,
            <Badge key="s" text={String(p.state ?? '')} /> as any,
            // Per position, because that is the unit a person decides on. The sell is capped at
            // what the broker actually holds — a degraded row's remainder is a phantom and
            // write_off's job, which is why both buttons exist and neither substitutes.
            <RowAction
              key="x"
              label="청산"
              danger={realOrders}
              onClick={() => setPending({
                module: moduleName,
                action: 'close_position',
                title: `${p.symbol} 를 시장가로 청산합니다`,
                facts: [
                  `전략 ${p.strategy_id} · 종목 ${p.symbol}`,
                  `수량 ${num(p.qty)} · 평균 단가 ${num(p.avg_price)}`,
                  `계좌 ${scope(p)}`,
                ],
                consequence: realOrders
                  ? '시장가 매도 주문을 냅니다.'
                  : '장부에서 바로 체결로 처리합니다.',
                real: realOrders,
                args: {
                  strategyId: p.strategy_id, symbol: p.symbol,
                  broker: p.broker, account: p.account,
                  orderType: 'market', store,
                },
                confirmLabel: '청산',
              })}
            /> as any,
          ])}
        />
        {holdings.length > 1 && (
          <div className="mt-1.5 flex justify-end">
            <RowAction
              label={`목록 모두 청산 (${holdings.length}건)`}
              danger={realOrders}
              onClick={() => setPending({
                module: moduleName,
                action: 'liquidate_all',
                title: '보유 종목을 모두 시장가로 청산합니다',
                facts: [
                  `대상 ${holdings.length}건 — ${holdings.map(h => String(h.symbol)).join(', ')}`,
                  `계좌 ${Array.from(new Set(holdings.map(scope))).join(' · ')}`,
                ],
                consequence: realOrders
                  ? '각 종목에 시장가 매도 주문을 냅니다.'
                  : '장부에서 모두 바로 체결로 처리합니다.',
                real: realOrders,
                args: { orderType: 'market', store },
                confirmLabel: '모두 청산',
              })}
            />
          </div>
        )}
      </Section>

      {/* Why each pass did what it did, the ones that ordered nothing included. Without it an
          hourly loop that held six times read exactly like one that never got as far as deciding
          (2026-10-01, the first TQQQ night): orders and fills only record what was traded. */}
      <Section title="판단 기록" count={decisions.length}>
        <DecisionLog rows={decisions} when={when} />
      </Section>

      {/* Sold out, and the row stays because it is where that strategy's realised profit lives.
          It is not a holding, so it is not listed as one. */}
      <Section title="청산 완료" count={closed.length}>
        <Table
          head={['전략', '종목', '실현 손익', '상태']}
          empty="청산된 매매가 없습니다."
          rows={closed.map(p => [
            String(p.strategy_id ?? ''),
            String(p.symbol ?? ''),
            <span key="r" className={tone(p.realized_pnl)}>{money(p.realized_pnl, String(p.currency ?? ""))}</span> as any,
            <Badge key="s" text={String(p.state ?? '')} /> as any,
          ])}
        />
      </Section>

      <Section title="주문" count={orders.length}>
        <Table
          maxH="max-h-72"
          head={['시각', '전략', '종목', '방향', '수량', '요청가', '체결', '평균', '상태', '사유']}
          empty="주문 기록이 없습니다."
          rows={orders.map(o => [
            when(o.ts_ms),
            String(o.strategy_id ?? ''),
            String(o.symbol ?? ''),
            String(o.side ?? ''),
            num(o.req_qty),
            num(o.req_price),
            num(o.filled_qty),
            num(o.filled_avg),
            <Badge key="s" text={String(o.state ?? '')} /> as any,
            // The error is why an order stopped being ordinary, and it is the thing you came for.
            String(o.error || o.reason || ''),
          ])}
        />
      </Section>

      <Section title="체결" count={ledger.length}>
        <Table
          maxH="max-h-72"
          head={['시각', '전략', '종목', '방향', '수량', '가격', '수수료', '실현 손익', '출처']}
          empty="체결이 없습니다."
          rows={ledger.map(l => [
            when(l.ts_ms),
            String(l.strategy_id ?? ''),
            String(l.symbol ?? ''),
            String(l.side ?? ''),
            num(l.qty),
            num(l.price),
            num(Number(l.fee ?? 0) + Number(l.tax ?? 0)),
            num(l.realized_pnl),
            String(l.source ?? ''),
          ])}
        />
      </Section>

      <Section title="종목 관리" count={screened.length}>
        <Table
          maxH="max-h-64"
          head={['매매', '종목', '편입', '마지막 확인']}
          empty="표시할 종목이 없습니다. 종목 관리 스케줄이 아직 실행되지 않았거나 순위 자료가 없습니다."
          rows={screened.map(r => [
            String(r.trade ?? ''),
            String(r.symbol ?? ''),
            when(r.enteredMs),
            when(r.lastSeenMs),
          ])}
        />
      </Section>

      <Section title="편입·이탈" count={screenEvents.length}>
        <Table
          maxH="max-h-52"
          head={['시각', '매매', '종목', '사건', '출처']}
          empty="편입·이탈 기록이 없습니다."
          rows={screenEvents.map(e => [
            when(e.ts_ms),
            String(e.trade_id ?? ''),
            String(e.symbol ?? ''),
            String(e.event ?? ''),
            String(e.detail_json ?? '').slice(0, 120),
          ])}
        />
      </Section>

      <Section title="이벤트" count={events.length}>
        <Table
          maxH="max-h-64"
          head={['시각', '종류', '전략', '내용']}
          empty="이벤트가 없습니다."
          rows={events.map(e => [
            when(e.ts_ms),
            String(e.kind ?? ''),
            String(e.strategy_id ?? ''),
            String(e.detail ?? '').slice(0, 200),
          ])}
        />
      </Section>
      {pending && (
        <ScreenActionDialog
          spec={pending}
          onClose={() => setPending(null)}
          onDone={load}
        />
      )}
    </div>
  );
}

/** One table per trade, and a run of passes that decided the same thing for the same reasons as one
 *  line. A coin loop holds 288 times a day for one reason; listed pass by pass that is a wall, and
 *  the change you came to find is somewhere in it. The folded line keeps the newest pass's numbers
 *  and opens to show every pass with its own price. */
function DecisionLog({ rows, when }: { rows: Row[]; when: (ms: any) => string }) {
  const [open, setOpen] = useState<Set<string>>(() => new Set());
  if (!rows.length) {
    return (
      <p className="px-1 py-3 text-[11px] text-slate-400 italic">
        아직 판단 기록이 없습니다. 매매를 한 번 실행하면 기록됩니다.
      </p>
    );
  }
  const toggle = (key: string) => setOpen(prev => {
    const next = new Set(prev);
    if (next.has(key)) next.delete(key); else next.add(key);
    return next;
  });
  const why = (text: any) => (
    // Reasons are sentences with numbers in them; they wrap inside their column instead of
    // stretching the row, and the table scrolls sideways for the rest as every table here does.
    <span className="block min-w-[16rem] max-w-[32rem] whitespace-normal">{String(text ?? '')}</span>
  );
  const trades = new Map<string, Row[]>();
  for (const r of rows) {
    const key = `${r.strategy_id}|${r.symbol ?? ''}`;
    if (!trades.has(key)) trades.set(key, []);
    trades.get(key)!.push(r);
  }
  return (
    <div className="flex min-w-0 flex-col gap-2">
      {Array.from(trades.entries()).map(([key, list]) => {
        // Newest first, so a run is consecutive rows with the same verdict and the same reasons.
        // A pass that became orders stands alone: each order has its own ending to show.
        const runs: Row[][] = [];
        for (const r of list) {
          const last = runs[runs.length - 1];
          if (last && !hasOrders(r) && !hasOrders(last[0])
            && last[0].verdict === r.verdict && last[0].codes === r.codes) last.push(r);
          else runs.push([r]);
        }
        const body: any[][] = [];
        for (const run of runs) {
          const head = run[0];
          const runKey = `${key}|${head.id}`;
          const folded = run.length > 1;
          const isOpen = open.has(runKey);
          body.push([
            folded ? (
              <button
                key="t"
                onClick={() => toggle(runKey)}
                className="flex items-center gap-1 text-left text-slate-700 hover:text-blue-600"
                aria-expanded={isOpen}
              >
                <span className="inline-block w-3 text-center text-slate-400">{isOpen ? '▾' : '▸'}</span>
                {when(run[run.length - 1].ts_ms)} ~ {when(head.ts_ms)} · {run.length}회
              </button>
            ) : when(head.ts_ms),
            <Verdict key="v" v={String(head.verdict ?? '')} />,
            <Outcome key="o" row={head} />,
            num(head.price),
            num(head.avg_price),
            <span key="p" className={tone(head.pnl_pct)}>{pct(head.pnl_pct)}</span>,
            why(head.why),
          ]);
          if (folded && isOpen) {
            for (const r of run) {
              body.push([
                <span key="t" className="pl-4 text-slate-400">{when(r.ts_ms)}</span>,
                '',
                '',
                num(r.price),
                num(r.avg_price),
                <span key="p" className={tone(r.pnl_pct)}>{pct(r.pnl_pct)}</span>,
                <span key="w" className="block min-w-[16rem] max-w-[32rem] whitespace-normal text-slate-500">
                  {String(r.why ?? '')}
                </span>,
              ]);
            }
          }
        }
        return (
          <div key={key} className="flex min-w-0 flex-col gap-1">
            <div className="flex items-baseline gap-1.5 text-[11px]">
              <span className="font-bold text-slate-600">{String(list[0].strategy_id ?? '')}</span>
              <span className="text-slate-400">{String(list[0].symbol ?? '')}</span>
            </div>
            <Table
              maxH="max-h-64"
              head={['시각', '판단', '주문·체결', '가격', '평균 단가', '수익률', '이유']}
              empty=""
              rows={body}
            />
          </div>
        );
      })}
    </div>
  );
}

function Section({ title, count, children }: { title: string; count: number; children: React.ReactNode }) {
  return (
    <div className="flex min-w-0 flex-col gap-1">
      <div className="flex items-baseline gap-1.5">
        <span className="text-xs font-bold text-slate-700">{title}</span>
        <span className="text-[10px] text-slate-400">{count}</span>
      </div>
      {children}
    </div>
  );
}
