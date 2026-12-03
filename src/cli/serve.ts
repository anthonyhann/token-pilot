// token-pilot serve — 本地 HTTP 服务（默认 127.0.0.1:17895）
// 路由：
//   GET  /           完整看板（注入当前数据）
//   GET  /panel      菜单栏面板预览
//   GET  /api/data   DashboardData JSON（前端轮询）
//   GET  /api/config 当前配置
//   POST /api/config 保存配置（设置弹窗写回）
//   GET  /api/optimizer/scan   扫宿主 / 引擎状态
//   POST /api/optimizer/plan   生成接入计划
//   POST /api/optimizer/apply  异步执行接入
//   POST /api/optimizer/rollback 异步回滚
// 后台每 10s 增量采集 + 重聚合，同时写 ~/.token-pilot/dashboard-data.json 给 Tauri 菜单栏。

import http from 'node:http';
import { readFileSync, writeFileSync, mkdirSync, existsSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { spawn } from 'node:child_process';
import { Collector } from '../core/collector.js';
import { autoOverrides } from '../core/price-fetch.js';
import { buildDashboardData } from '../core/aggregate.js';
import { loadPricingWithOverrides } from '../core/pricing.js';
import { loadConfig, saveConfig, fxRate, monthlyBudgetCny, DATA_PATH, CONFIG_DIR } from '../core/config.js';
import { notify } from '../core/alert.js';
import { applyClaudeAutoCompact } from '../core/autocompact.js';
import { costOf } from '../core/pricing.js';
import { detectRetryLoops } from '../core/retry-detector.js';
import { notifyRetryLoops } from '../core/breaker.js';
import { installRtk, uninstallRtk, rtkStatus } from '../core/rtk.js';
import type { DashboardData } from '../core/contract.js';
import type { TokenPilotConfig } from '../core/config.js';
import {
  applyOptimizerSelection,
  buildOptimizerPlan,
  rollbackOptimizer,
  scanOptimizer,
} from '../core/optimizer/index.js';
import type { OptimizerJob, OptimizerProfile } from '../core/optimizer/types.js';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const WEB_DIR = path.resolve(__dirname, '../../web');

export function readWebAsset(name: string): string | null {
  const p = path.join(WEB_DIR, name);
  if (!existsSync(p)) return null;
  return readFileSync(p, 'utf8');
}

export function injectData(html: string, data: DashboardData): string {
  const json = JSON.stringify(data).replace(/</g, '\\u003c');
  return html.replace('window.__TP_DATA__=null;', `window.__TP_DATA__=${json};`);
}

export function writeDashboardDataFile(data: DashboardData): void {
  mkdirSync(CONFIG_DIR, { recursive: true });
  writeFileSync(DATA_PATH, JSON.stringify(data), 'utf8');
}

export interface ServeState {
  collector: Collector;
  data: DashboardData | null;
  refreshing: boolean;
  lastAlertPct: number;
  compactNotifiedAt?: Map<string, number>;
}

export async function refreshOnce(state: ServeState): Promise<DashboardData> {
  const cfg = loadConfig();
  const pricing = loadPricingWithOverrides({ ...autoOverrides(), ...(cfg.priceOverrides ?? {}) }, fxRate(cfg));
  const { events, contentEvents } = await state.collector.sync();
  const data = await buildDashboardData(events, cfg, pricing, contentEvents ?? []);
  state.data = data;
  writeDashboardDataFile(data);
  // 预算告警（每跨一次阈值提醒一次）
  if (data.budget) {
    const threshold = cfg.alertOnPercent ?? 80;
    const pct = data.budget.pct;
    if (pct >= threshold && Math.floor(pct / 10) > Math.floor(state.lastAlertPct / 10)) {
      notify('token-pilot 预算告警', `本月已用 ${pct.toFixed(0)}%（${data.budget.spentCny.toFixed(0)} / ${data.budget.monthlyCny.toFixed(0)} 元）`);
    }
    state.lastAlertPct = pct;
  }

  // 打转熔断：近 7 天检测到打转就主动通知（每会话每天一次）
  try {
    const weekAgo = Date.now() - 7 * 86400_000;
    const weekEvents = (await state.collector.sync()).events.filter((e) => e.timestamp >= weekAgo);
    const alerts = detectRetryLoops(weekEvents, (m, u) => costOf(m, u, pricing), { minCallsPerSession: 30, minCostUsd: 0.3 });
    notifyRetryLoops(alerts);
  } catch { /* 不阻塞 */ }

  // 自动压缩提醒（开关开着时）：超阈值会话发系统通知，单会话 30min 冷却
  const ac = cfg.autoCompact;
  if (ac?.enabled && data.live.sessions.some((s) => s.needsCompact)) {
    if (!state.compactNotifiedAt) state.compactNotifiedAt = new Map();
    const threshold = ac.thresholdTokens ?? 100_000;
    for (const s of data.live.sessions) {
      if (!s.needsCompact) continue;
      const last = state.compactNotifiedAt.get(s.key) ?? 0;
      if (Date.now() - last < 30 * 60_000) continue;
      state.compactNotifiedAt.set(s.key, Date.now());
      notify(
        'token-pilot · 该压缩上下文了',
        `${s.agent} 会话上下文 ${Math.round((s.ctxTokens ?? threshold) / 1000)}K tokens，后续每轮都全量重发。到对应窗口跑 /compact 可立即降本。`,
      );
    }
  }
  return data;
}

function readBody(req: http.IncomingMessage): Promise<string> {
  return new Promise((resolve, reject) => {
    let buf = '';
    req.on('data', (c) => { buf += c; if (buf.length > 1_000_000) req.destroy(); });
    req.on('end', () => resolve(buf));
    req.on('error', reject);
  });
}

export async function serve(port = 17895): Promise<void> {
  const state: ServeState = { collector: new Collector(), data: null, refreshing: false, lastAlertPct: 0 };
  const optimizerJobs = new Map<string, OptimizerJob>();
  let optimizerRunning = false;

  const refresh = async () => {
    if (state.refreshing) return;
    state.refreshing = true;
    try { await refreshOnce(state); } catch { /* 下一轮再来 */ } finally { state.refreshing = false; }
  };
  await refresh();
  setInterval(refresh, 10_000);

  const server = http.createServer(async (req, res) => {
    const url = (req.url ?? '/').split('?')[0];
    try {
      if (url === '/api/data') {
        res.writeHead(200, { 'content-type': 'application/json; charset=utf-8', 'cache-control': 'no-store' });
        res.end(JSON.stringify(state.data ?? {}));
        return;
      }
      if (url === '/api/optimizer/scan' && req.method === 'GET') {
        const scan = await scanOptimizer();
        res.writeHead(200, { 'content-type': 'application/json; charset=utf-8', 'cache-control': 'no-store' });
        res.end(JSON.stringify(scan));
        return;
      }
      if (url === '/api/optimizer/plan' && req.method === 'POST') {
        const body = await readBody(req);
        const payload = JSON.parse(body || '{}') as { profile?: OptimizerProfile; hostIds?: string[] };
        const scan = await scanOptimizer();
        const plan = buildOptimizerPlan(
          scan,
          payload.profile === 'deep' ? 'deep' : 'safe',
          Array.isArray(payload.hostIds) ? payload.hostIds.filter((x): x is string => typeof x === 'string') : undefined,
        );
        res.writeHead(200, { 'content-type': 'application/json; charset=utf-8', 'cache-control': 'no-store' });
        res.end(JSON.stringify(plan));
        return;
      }
      if (url === '/api/optimizer/apply' && req.method === 'POST') {
        if (optimizerRunning) {
          res.writeHead(409, { 'content-type': 'application/json; charset=utf-8' });
          res.end(JSON.stringify({ ok: false, error: '已有省 token 任务在运行' }));
          return;
        }
        const body = await readBody(req);
        const payload = JSON.parse(body || '{}') as { profile?: OptimizerProfile; hostIds?: string[] };
        const job: OptimizerJob = {
          id: `job-${Date.now()}-${Math.random().toString(16).slice(2, 8)}`,
          kind: 'apply',
          status: 'running',
          startedAt: Date.now(),
          message: '正在执行接入计划…',
          steps: [],
        };
        optimizerJobs.set(job.id, job);
        optimizerRunning = true;
        void (async () => {
          try {
            const r = await applyOptimizerSelection(
              payload.profile === 'deep' ? 'deep' : 'safe',
              Array.isArray(payload.hostIds) ? payload.hostIds.filter((x): x is string => typeof x === 'string') : undefined,
            );
            job.status = r.ok ? 'ok' : 'failed';
            job.message = r.message;
            job.steps = r.steps;
            job.scan = r.scan;
          } catch (e) {
            job.status = 'failed';
            job.message = e instanceof Error ? e.message : String(e);
          } finally {
            job.finishedAt = Date.now();
            optimizerRunning = false;
          }
        })();
        res.writeHead(202, { 'content-type': 'application/json; charset=utf-8', 'cache-control': 'no-store' });
        res.end(JSON.stringify({ ok: true, jobId: job.id }));
        return;
      }
      if (url === '/api/optimizer/rollback' && req.method === 'POST') {
        if (optimizerRunning) {
          res.writeHead(409, { 'content-type': 'application/json; charset=utf-8' });
          res.end(JSON.stringify({ ok: false, error: '已有省 token 任务在运行' }));
          return;
        }
        const job: OptimizerJob = {
          id: `job-${Date.now()}-${Math.random().toString(16).slice(2, 8)}`,
          kind: 'rollback',
          status: 'running',
          startedAt: Date.now(),
          message: '正在回滚接入配置…',
          steps: [],
        };
        optimizerJobs.set(job.id, job);
        optimizerRunning = true;
        void (async () => {
          try {
            const r = await rollbackOptimizer();
            job.status = r.ok ? 'ok' : 'failed';
            job.message = r.message;
            job.steps = r.steps;
            job.scan = r.scan;
          } catch (e) {
            job.status = 'failed';
            job.message = e instanceof Error ? e.message : String(e);
          } finally {
            job.finishedAt = Date.now();
            optimizerRunning = false;
          }
        })();
        res.writeHead(202, { 'content-type': 'application/json; charset=utf-8', 'cache-control': 'no-store' });
        res.end(JSON.stringify({ ok: true, jobId: job.id }));
        return;
      }
      if (url === '/api/optimizer/job' && req.method === 'GET') {
        const id = new URL(req.url ?? '/', 'http://127.0.0.1').searchParams.get('id') ?? '';
        const job = optimizerJobs.get(id);
        if (!job) {
          res.writeHead(404, { 'content-type': 'application/json; charset=utf-8' });
          res.end(JSON.stringify({ ok: false, error: '任务不存在或已过期' }));
          return;
        }
        res.writeHead(200, { 'content-type': 'application/json; charset=utf-8', 'cache-control': 'no-store' });
        res.end(JSON.stringify(job));
        return;
      }
      // 测试连接：用「本次输入的 key」直接打一次接口。
      // 必须先于保存就能测——否则用户得先存一个可能错的 key 才能验证。
      // 测试连接：用「本次输入的 key」直接打一次接口。
      // 必须先于保存就能测——否则用户得先存一个可能错的 key 才能验证。
      // 逻辑在 core 里（testEndpoints），桌面端通过 Tauri 命令走同一条路径。
      if (url === '/api/quota/test' && req.method === 'POST') {
        const body = await readBody(req);
        const { keys, customs } = JSON.parse(body || '{}') as {
          keys?: Record<string, string>;
          customs?: unknown[];
        };
        const { testEndpoints } = await import('../core/quota/providers/declarative.js');
        const results = await testEndpoints(
          keys ?? {},
          Array.isArray(customs) ? (customs as Parameters<typeof testEndpoints>[1]) : [],
        );
        res.writeHead(200, {
          'content-type': 'application/json; charset=utf-8',
          'cache-control': 'no-store',
        });
        res.end(JSON.stringify({ results }));
        return;
      }
      if (url === '/api/config' && req.method === 'GET') {
        res.writeHead(200, { 'content-type': 'application/json; charset=utf-8' });
        res.end(JSON.stringify(loadConfig()));
        return;
      }
      if (url === '/api/config' && req.method === 'POST') {
        const body = await readBody(req);
        const patch = JSON.parse(body) as Partial<TokenPilotConfig> & {
          customEndpoints?: unknown;
        };
        // 自定义端点单独存文件：它们是端点定义，不是「配置开关」，
        // 混在 config.json 里以后做迁移会互相牵连。
        if (Array.isArray(patch.customEndpoints)) {
          const { saveCustomEndpoints } = await import('../core/quota/providers/declarative.js');
          try {
            await saveCustomEndpoints(
              patch.customEndpoints as Parameters<typeof saveCustomEndpoints>[0],
            );
          } catch {
            // 写失败不该拖垮整个设置保存，用户其它的改动仍然生效
          }
        }
        const cur = loadConfig();
        const { customEndpoints: _ignored, ...rest } = patch;
        const next: TokenPilotConfig = { ...cur, ...rest };
        // 用户明示后，写 Claude Code 的 autoCompactEnabled
        if (next.autoCompact?.applyClaudeCode) {
          const r = applyClaudeAutoCompact(next.autoCompact.enabled);
          if (!r.ok) {
            res.writeHead(500, { 'content-type': 'application/json; charset=utf-8' });
            res.end(JSON.stringify({ ok: false, error: r.message }));
            return;
          }
        }
        // RTK 安装层：勾选且未装 → 装；取消勾选且已装 → 卸
        // 原则：RTK 失败**不阻塞其他设置的保存**——用户改预算/价格时不该因为装不上 rtk 而全丢。
        // 但失败原因必须带回前端，不能吞掉。
        let rtkNote: { ok: boolean; message: string } | null = null;
        if (next.autoCompact && typeof next.autoCompact.installRtk === 'boolean') {
          const st = await rtkStatus();
          if (next.autoCompact.installRtk && st.source !== 'ours') {
            const r = await installRtk();
            rtkNote = { ok: r.ok, message: r.message };
            // 装失败时把勾选还原，避免配置声称已装而实际没装
            if (!r.ok) next.autoCompact.installRtk = false;
          } else if (!next.autoCompact.installRtk && st.source === 'ours') {
            const r = await uninstallRtk();
            rtkNote = { ok: r.ok, message: r.message };
            if (!r.ok) next.autoCompact.installRtk = true;
          }
        }
        saveConfig(next);
        await refresh();
        res.writeHead(200, { 'content-type': 'application/json; charset=utf-8' });
        res.end(JSON.stringify({ ok: true, rtk: rtkNote }));
        return;
      }
      if (url === '/' || url === '/index.html') {
        const html = readWebAsset('dashboard.html');
        if (!html || !state.data) {
          res.writeHead(503, { 'content-type': 'text/plain; charset=utf-8' });
          res.end('看板资源未就绪');
          return;
        }
        res.writeHead(200, { 'content-type': 'text/html; charset=utf-8' });
        res.end(injectData(html, state.data));
        return;
      }
      if (url === '/panel') {
        const html = readWebAsset('panel.html');
        if (!html || !state.data) {
          res.writeHead(503, { 'content-type': 'text/plain; charset=utf-8' });
          res.end('面板资源未就绪');
          return;
        }
        res.writeHead(200, { 'content-type': 'text/html; charset=utf-8' });
        res.end(injectData(html, state.data));
        return;
      }
      res.writeHead(404); res.end('not found');
    } catch (e) {
      res.writeHead(500); res.end(String(e));
    }
  });

  await new Promise<void>((resolve) => server.listen(port, '127.0.0.1', resolve));
  console.log(`token-pilot serve · http://127.0.0.1:${port}（数据不出本机）`);
  console.log(`菜单栏面板预览：http://127.0.0.1:${port}/panel`);
  // 自动打开看板
  try {
    const opener = process.platform === 'darwin' ? 'open' : process.platform === 'win32' ? 'cmd' : 'xdg-open';
    const args = process.platform === 'win32' ? ['/c', 'start', `http://127.0.0.1:${port}`] : [`http://127.0.0.1:${port}`];
    spawn(opener, args, { detached: true, stdio: 'ignore' }).unref();
  } catch { /* 手动打开即可 */ }
}

// dash 命令：静态 bake 一份带数据的 HTML（不起服务）
export async function bakeDashboard(): Promise<string> {
  const state: ServeState = { collector: new Collector(), data: null, refreshing: false, lastAlertPct: 0 };
  const data = await refreshOnce(state);
  const html = readWebAsset('dashboard.html');
  if (!html) throw new Error('web/dashboard.html 不存在');
  const out = path.join(CONFIG_DIR, 'dashboard.html');
  writeFileSync(out, injectData(html, data), 'utf8');
  return out;
}

export function budgetLine(cfg: TokenPilotConfig): string {
  const b = monthlyBudgetCny(cfg);
  return b ? `¥${b}` : '未设置';
}
