import { NextRequest, NextResponse } from 'next/server';
import {
  runNow,
  listCron,
  getLogs,
  listOccurrences,
  consumeNotifications,
  clearLogs,
  cancelCron,
  updateCron,
} from '../../../lib/api-gen/schedule';
import { withAuth } from '../../../lib/with-api-error';
import { normalizeCronJob } from '../../../lib/util/cron-job';

/** POST /api/cron?action=run&jobId=xxx — 기존 cron 잡 즉시 1회 트리거 */
export const POST = withAuth(async (req: NextRequest) => {
  const action = req.nextUrl.searchParams.get('action');
  if (action !== 'run') return NextResponse.json({ error: '지원하지 않는 action — ?action=run 만 허용' }, { status: 400 });
  const jobId = req.nextUrl.searchParams.get('jobId');
  if (!jobId) return NextResponse.json({ error: 'jobId 필요' }, { status: 400 });
  // fire-and-forget — 긴 LLM 호출 대기 안 함. 클라이언트는 cron-logs SSE 또는 폴링으로 결과 확인
  void runNow({ jobId });
  return NextResponse.json({ success: true, message: '실행을 시작했습니다. 결과는 실행 로그에서 확인할 수 있습니다.' });
});

/** GET /api/cron — 크론 잡 목록 + 실행 로그 + 페이지 열기 알림.
 *  admin scope only — hub-scoped 자료 (owner='hub:<id>') 필터로 제외 (visitor 의 사적 cron 노출 차단). */
export const GET = withAuth(async (req: NextRequest) => {
  const jobsRes = await listCron();
  if (!jobsRes.ok) {
    return NextResponse.json({ error: jobsRes.message }, { status: 500 });
  }
  const logsRes = await getLogs({ limit: 50n });
  if (!logsRes.ok) {
    return NextResponse.json({ error: logsRes.message }, { status: 500 });
  }

  // ?notify=poll → 알림 소비 (조회 후 삭제)
  let notifications: unknown[] = [];
  if (req.nextUrl.searchParams.get('notify') === 'poll') {
    const notifRes = await consumeNotifications();
    if (!notifRes.ok) {
      return NextResponse.json({ error: notifRes.message }, { status: 500 });
    }
    notifications = notifRes.data ?? [];
  }

  // 캘린더 투영용 — ?from=YYYY-MM-DD&to=YYYY-MM-DD 구간의 cron 발화 시각 (admin scope, owner 미지정).
  let occurrences: unknown[] = [];
  const from = req.nextUrl.searchParams.get('from');
  const to = req.nextUrl.searchParams.get('to');
  if (from && to) {
    const occRes = await listOccurrences({ fromDate: from, toDate: to });
    if (occRes.ok) occurrences = occRes.data ?? [];
  }
  // ?jobs=a,b — only these jobs' occurrences. The scheduler list reads a few jobs' firing times;
  // a job that fires every five minutes is five hundred rows it would carry for nothing.
  const onlyJobs = req.nextUrl.searchParams.get('jobs');
  if (onlyJobs) {
    const want = new Set(onlyJobs.split(',').filter(Boolean));
    occurrences = occurrences.filter((o: any) => typeof o?.jobId === 'string' && want.has(o.jobId));
  }

  // hub-scoped 자료 필터 — owner 시작 'hub:' 모두 제외 (admin 자료만 표시).
  const adminJobs = (jobsRes.data ?? [])
    .filter((j: any) => !j.owner || !j.owner.startsWith('hub:'))
    .map(normalizeCronJob);

  return NextResponse.json({
    jobs: adminJobs,
    logs: logsRes.data ?? [],
    occurrences,
    notifications,
  });
});

/** DELETE /api/cron?jobId=xxx — 크론 잡 해제, DELETE /api/cron?logs=clear — 로그 전체 삭제 */
export const DELETE = withAuth(async (req: NextRequest) => {
  if (req.nextUrl.searchParams.get('logs') === 'clear') {
    const res = await clearLogs();
    if (!res.ok) return NextResponse.json({ error: res.message }, { status: 500 });
    return NextResponse.json({ success: true });
  }

  const jobId = req.nextUrl.searchParams.get('jobId');
  if (!jobId) return NextResponse.json({ error: 'jobId 필요' }, { status: 400 });

  const res = await cancelCron({ jobId });
  if (!res.ok) {
    const status = res.code === 'NOT_FOUND' ? 404 : 500;
    return NextResponse.json({ error: res.message }, { status });
  }
  return NextResponse.json({ success: true });
});

/** PUT /api/cron — 크론 잡 수정 (해제 후 재등록) */
export const PUT = withAuth(async (req: NextRequest) => {
  const body = await req.json();
  const {
    jobId, targetPath, cronTime, runAt, delaySec, startAt, endAt, inputData, pipeline,
    title, description, oneShot, runWhen, retry, notify, executionMode, agentPrompt, showInCalendar,
    zone,
  } = body;
  if (!jobId) {
    return NextResponse.json({ error: 'jobId 필수' }, { status: 400 });
  }

  const res = await updateCron({
    jobId,
    targetPath: targetPath || '',
    mode: 'cron',
    cronTime,
    runAt,
    delaySec,
    startAt,
    endAt,
    inputDataJson: inputData !== undefined ? JSON.stringify(inputData) : undefined,
    pipelineJson: pipeline !== undefined ? JSON.stringify(pipeline) : undefined,
    title,
    description,
    oneShot,
    runWhenJson: runWhen !== undefined ? JSON.stringify(runWhen) : undefined,
    retryJson: retry !== undefined ? JSON.stringify(retry) : undefined,
    notifyJson: notify !== undefined ? JSON.stringify(notify) : undefined,
    executionMode,
    agentPrompt,
    showInCalendar,
    // 'auto' = follow the setting; omitted = the adapter pins the current zone.
    zone,
  });
  if (!res.ok) {
    const status = res.code === 'INVALID_ARGUMENT' ? 400 : 500;
    return NextResponse.json({ error: res.message }, { status });
  }
  return NextResponse.json({ success: true });
});
