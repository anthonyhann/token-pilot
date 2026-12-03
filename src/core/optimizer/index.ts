// 省 token 编排层
//
// 一套扫描 -> 计划 -> 应用 -> 验证 -> 回滚的闭环。
// 原则：
//   - 能用上游官方命令就不手写宿主配置；
//   - 每个宿主独立事务，失败只回滚它自己；
//   - 外部已有的 RTK/bili 只使用、不擅自卸载；
//   - 桌面端没有接入缝的宿主明确标 unsupported，不伪造成成功。

import { execFile } from 'node:child_process';
import { existsSync } from 'node:fs';
import path from 'node:path';
import os from 'node:os';
import crypto from 'node:crypto';
import { promisify } from 'node:util';
import type {
  ApplyResult,
  EngineStatus,
  FileSnapshot,
  HostRecipe,
  HostScan,
  ManagedHost,
  OptimizerJob,
  OptimizerPlan,
  OptimizerProfile,
  OptimizerScan,
  PlanStep,
  RiskLevel,
} from './types.js';
import { HOST_RECIPES } from './hosts.js';
import {
  configureRtkAgent,
  installRtkBinary,
  isRtkAgentConfigured,
  rtkInitArgs,
  rtkStatus,
  unconfigureRtkAgent,
  type RtkAgent,
} from '../rtk.js';
import {
  biliPluginInstall,
  biliPluginList,
  biliPluginRemove,
  biliStatus,
  installBili,
  isBiliPluginListed,
  nodeSupportsBili,
} from './bili.js';
import {
  beginTransaction,
  captureAfterHashes,
  captureAfterHashesFor,
  loadOptimizerState,
  rollbackTransaction,
  saveOptimizerState,
  snapshotPath,
} from './state.js';

const execFileP = promisify(execFile);
const HOME = os.homedir();

/**
 * 宿主配方里的路径有两种写法：'~/.foo' 和 '.foo'。
 * 两者都必须相对 HOME；不能相对进程 cwd，否则事务会备份到仓库目录里。
 */
export function resolveOptimizerPath(p: string, home = HOME): string {
  if (p === '~') return home;
  if (p.startsWith('~/')) return path.join(home, p.slice(2));
  if (path.isAbsolute(p)) return p;
  return path.join(home, p);
}

function expandHome(p: string): string {
  return resolveOptimizerPath(p, HOME);
}

async function which(cmd: string): Promise<string | undefined> {
  const bin = process.platform === 'win32' ? 'where' : 'which';
  try {
    const r = await execFileP(bin, [cmd], { timeout: 4_000 });
    const line = (r.stdout || '').split('\n').map((s) => s.trim()).find(Boolean);
    return line || undefined;
  } catch {
    return undefined;
  }
}

async function commandVersion(cmd: string): Promise<string | undefined> {
  try {
    const r = await execFileP(cmd, ['--version'], { timeout: 4_000, maxBuffer: 512 * 1024 });
    return (r.stdout || r.stderr || '').split('\n').map((s) => s.trim()).find(Boolean);
  } catch {
    return undefined;
  }
}

function firstExisting(paths: string[]): string | undefined {
  return paths.find((p) => {
    if (!p) return false;
    try { return existsSync(expandHome(p)); } catch { return false; }
  });
}

function findMacApp(appName: string): string | undefined {
  if (process.platform !== 'darwin') return undefined;
  const candidates = [
    path.join('/Applications', appName),
    path.join(HOME, 'Applications', appName),
  ];
  return firstExisting(candidates);
}

function findWinApp(rel: string): string | undefined {
  if (process.platform !== 'win32') return undefined;
  const roots = [process.env.LOCALAPPDATA, process.env.APPDATA, process.env.ProgramFiles].filter(Boolean) as string[];
  return firstExisting(roots.map((r) => path.join(r, rel)));
}

async function rtkEngineStatus(): Promise<EngineStatus> {
  const st = await rtkStatus();
  return {
    id: 'rtk',
    name: 'RTK',
    installed: st.installed,
    usable: st.installed && st.edition !== 'oss',
    version: st.version,
    source: st.source,
    detail: st.detail,
  };
}

async function biliEngineStatus(): Promise<EngineStatus> {
  const st = await biliStatus();
  const state = loadOptimizerState();
  const rec = state.engines.bili;
  return {
    ...st,
    source: rec?.installedByUs ? 'ours' : st.source,
    detail: rec?.installedByUs ? `${st.detail}（由 token-pilot 安装）` : st.detail,
  };
}

function hostSupport(recipe: HostRecipe): 'auto' | 'assisted' | 'unsupported' {
  if (recipe.support === 'unsupported') return 'unsupported';
  if (recipe.rtkAgent || recipe.bili?.mode === 'plugin') return 'auto';
  if (recipe.bili?.mode === 'launcher' || recipe.bili?.mode === 'assisted') return 'assisted';
  return recipe.support;
}

async function detectHost(
  recipe: HostRecipe,
  biliList: string,
  state: ReturnType<typeof loadOptimizerState>,
): Promise<HostScan> {
  let detectedAt: string | undefined;
  let version: string | undefined;

  for (const cmd of recipe.commands ?? []) {
    const p = await which(cmd);
    if (p) {
      detectedAt = p;
      version = await commandVersion(cmd);
      break;
    }
  }
  if (!detectedAt) {
    detectedAt = firstExisting(recipe.paths ?? []);
  }
  if (!detectedAt) {
    for (const app of recipe.macApps ?? []) {
      detectedAt = findMacApp(app);
      if (detectedAt) break;
    }
  }
  if (!detectedAt) {
    for (const p of recipe.winPaths ?? []) {
      detectedAt = findWinApp(p);
      if (detectedAt) break;
    }
  }

  const installed = !!detectedAt;
  const rtkSupported = !!recipe.rtkAgent;
  const rtkConfigured = !!(recipe.rtkAgent && isRtkAgentConfigured(recipe.rtkAgent as RtkAgent));
  const biliMode = recipe.bili?.mode ?? 'none';
  const biliClient = recipe.bili?.client;
  const biliConfigured = !!(
    (biliClient && isBiliPluginListed(biliList, biliClient)) ||
    (biliClient && state.hosts[recipe.id]?.biliConfiguredByUs)
  );
  const support = hostSupport(recipe);

  return {
    id: recipe.id,
    name: recipe.name,
    kind: recipe.kind,
    installed,
    detectedAt,
    version,
    support,
    risk: recipe.risk,
    detail: recipe.detail,
    requiresRestart: recipe.requiresRestart,
    rtkSupported,
    rtkConfigured,
    biliMode,
    biliClient,
    biliConfigured,
    selectedByDefault: !!(installed && support === 'auto' && recipe.defaultSelected !== false),
  };
}

export async function scanOptimizer(): Promise<OptimizerScan> {
  const state = loadOptimizerState();
  const [rtk, bili] = await Promise.all([rtkEngineStatus(), biliEngineStatus()]);
  const list = bili.installed ? await biliPluginList() : { ok: false, out: '', err: '' };
  const hosts = await Promise.all(HOST_RECIPES.map((r) => detectHost(r, list.out, state)));
  const installedHosts = hosts.filter((h) => h.installed);
  const summary = {
    detected: installedHosts.length,
    auto: installedHosts.filter((h) => h.support === 'auto').length,
    assisted: installedHosts.filter((h) => h.support === 'assisted').length,
    unsupported: installedHosts.filter((h) => h.support === 'unsupported').length,
    selected: installedHosts.filter((h) => h.selectedByDefault).length,
  };
  state.lastScanAt = Date.now();
  saveOptimizerState(state);
  return {
    generatedAt: Date.now(),
    engines: [rtk, bili],
    hosts,
    summary,
    managedHostIds: Object.keys(state.hosts),
  };
}

function stepId(parts: string[]): string {
  return parts.join(':') + ':' + crypto.randomBytes(3).toString('hex');
}

function configureRtkStep(host: HostScan, agent: string): PlanStep {
  return {
    id: stepId(['rtk', host.id]),
    engine: 'rtk',
    hostId: host.id,
    kind: 'configure-host',
    title: `接入 ${host.name} 的 RTK hook`,
    detail: `执行 rtk init，并让 ${host.name} 的工具输出先进压缩层。`,
    risk: 'low',
    requiresRestart: !!host.requiresRestart,
    command: `rtk ${rtkInitArgs(agent as RtkAgent).join(' ')}`,
    state: 'pending',
  };
}

function configureBiliStep(host: HostScan, client: string): PlanStep {
  return {
    id: stepId(['bili', host.id]),
    engine: 'bili',
    hostId: host.id,
    kind: 'configure-host',
    title: `接入 ${host.name} 的 billion-context`,
    detail: `执行 bili plugin install ${client}，由 bili 管理会话压缩。`,
    risk: 'medium',
    requiresRestart: !!host.requiresRestart,
    command: `bili plugin install ${client}`,
    state: 'pending',
  };
}

function manualStep(host: HostScan, detail: string): PlanStep {
  return {
    id: stepId(['manual', host.id]),
    hostId: host.id,
    kind: 'manual',
    title: `${host.name} 需要手动启用`,
    detail,
    risk: host.risk,
    requiresRestart: !!host.requiresRestart,
    state: 'pending',
  };
}

export function buildOptimizerPlan(
  scan: OptimizerScan,
  profile: OptimizerProfile,
  hostIds?: string[],
): OptimizerPlan {
  const selectedIds = hostIds?.length
    ? hostIds
    : scan.hosts.filter((h) => h.selectedByDefault).map((h) => h.id);
  const selected = new Set(selectedIds);
  const hosts = scan.hosts.filter((h) => h.installed && selected.has(h.id) && h.support !== 'unsupported');
  const steps: PlanStep[] = [];
  const rtk = scan.engines.find((e) => e.id === 'rtk')!;
  const bili = scan.engines.find((e) => e.id === 'bili')!;

  const needRtk = hosts.some((h) => h.rtkSupported && !h.rtkConfigured);
  const needBili = hosts.some((h) => h.biliMode === 'plugin' && !h.biliConfigured);

  if (needRtk && !rtk.installed) {
    steps.push({
      id: stepId(['install', 'rtk']),
      engine: 'rtk',
      kind: 'install-engine',
      title: '安装 RTK',
      detail: '安装带压缩引擎的 RTK；外部已有版本时只使用、不重复安装。',
      risk: 'low',
      state: 'pending',
      command: process.platform === 'win32' ? 'winget install rtk-ai.rtk' : 'brew install rtk',
    });
  } else if (needRtk && !rtk.usable) {
    steps.push({
      id: stepId(['manual', 'rtk-oss']),
      engine: 'rtk',
      kind: 'manual',
      title: '先处理 rtk-oss',
      detail: '检测到 rtk-oss（不含压缩引擎），与完整版互斥；请先卸载后再执行计划。',
      risk: 'medium',
      state: 'pending',
    });
  }

  if (needBili && !bili.installed) {
    steps.push({
      id: stepId(['install', 'bili']),
      engine: 'bili',
      kind: 'install-engine',
      title: '安装 billion-context',
      detail: nodeSupportsBili()
        ? '通过 npm 安装；代理由 bili 自己管理，token-pilot 不接管请求内容。'
        : `bili 需要 Node.js >= 20，当前为 ${process.version}；计划执行时会明确失败，不会假装成功。`,
      risk: 'medium',
      state: 'pending',
      command: process.platform === 'win32'
        ? 'npm install -g billion-context'
        : 'npm install -g billion-context --prefix=~/.local',
    });
  }

  for (const h of hosts) {
    const recipe = HOST_RECIPES.find((r) => r.id === h.id);
    if (!recipe) continue;
    if (h.rtkSupported && !h.rtkConfigured && recipe.rtkAgent) {
      steps.push(configureRtkStep(h, recipe.rtkAgent));
    }
    if (h.biliMode === 'plugin' && !h.biliConfigured && h.biliClient) {
      steps.push(configureBiliStep(h, h.biliClient));
    }
    if (profile === 'deep' && (h.biliMode === 'launcher' || h.biliMode === 'assisted')) {
      steps.push(manualStep(
        h,
        h.biliMode === 'launcher'
          ? `完整 bili 压缩需要用 \`bili ${h.biliClient ?? '<client>'}\` 启动；不会偷偷改你的登录链路。`
          : (recipe.bili?.detail ?? '该宿主需要应用级代理或自定义 provider，当前不自动写系统代理。'),
      ));
    }
  }

  if (hosts.length === 0) {
    steps.push({
      id: stepId(['empty']),
      kind: 'manual',
      title: '没有可自动适配的宿主',
      detail: '先安装/打开一个受支持的 Agent 或 CLI，再重新扫描。',
      risk: 'low',
      state: 'pending',
    });
  }

  const summary = {
    ...scan.summary,
    selected: hosts.length,
  };
  return {
    id: `plan-${Date.now()}-${crypto.randomBytes(3).toString('hex')}`,
    createdAt: Date.now(),
    profile,
    hostIds: hosts.map((h) => h.id),
    engines: scan.engines,
    hosts: scan.hosts,
    steps,
    summary,
  };
}

async function snapshotHostFiles(hostId: string, tx: ReturnType<typeof beginTransaction>): Promise<FileSnapshot[]> {
  const recipe = HOST_RECIPES.find((r) => r.id === hostId);
  if (!recipe) return [];
  const out: FileSnapshot[] = [];
  for (const p of recipe.configPaths ?? []) {
    out.push(...snapshotPath(tx, expandHome(p)));
  }
  return out;
}

function riskOrder(r: RiskLevel): number {
  return r === 'low' ? 0 : r === 'medium' ? 1 : 2;
}

export async function applyOptimizerPlan(plan: OptimizerPlan): Promise<ApplyResult> {
  const state = loadOptimizerState();
  const tx = beginTransaction(`apply ${plan.id}`);
  const hostFiles = new Map<string, FileSnapshot[]>();
  const originalHosts = new Map<string, ManagedHost | undefined>();
  const successes = new Map<string, { rtk?: boolean; bili?: boolean }>();
  let engineFailure = false;

  const sorted = [...plan.steps].sort((a, b) => {
    if (a.kind === 'install-engine' && b.kind !== 'install-engine') return -1;
    if (b.kind === 'install-engine' && a.kind !== 'install-engine') return 1;
    return riskOrder(a.risk) - riskOrder(b.risk);
  });

  for (const step of sorted) {
    if (step.kind === 'manual') {
      step.state = 'skipped';
      step.message = step.detail;
      continue;
    }
    step.state = 'running';
    try {
      if (step.kind === 'install-engine' && step.engine === 'rtk') {
        const before = await rtkStatus();
        const r = await installRtkBinary();
        if (!r.ok) throw new Error(r.message);
        const after = await rtkStatus();
        state.engines.rtk = {
          installedByUs: before.source === 'ours' || !before.installed,
          version: after.version,
          installedAt: Date.now(),
          method: before.installed ? 'existing' : 'auto',
        };
        step.state = 'ok';
        step.message = r.message;
        continue;
      }
      if (step.kind === 'install-engine' && step.engine === 'bili') {
        const before = await biliStatus();
        const r = await installBili();
        if (!r.ok) throw new Error(r.message);
        state.engines.bili = { installedByUs: !before.installed, installedAt: Date.now(), method: 'npm' };
        step.state = 'ok';
        step.message = r.message;
        continue;
      }
      if (step.kind === 'configure-host' && step.hostId) {
        if (!originalHosts.has(step.hostId)) {
          const prev = state.hosts[step.hostId];
          originalHosts.set(step.hostId, prev ? JSON.parse(JSON.stringify(prev)) as ManagedHost : undefined);
        }
        if (!hostFiles.has(step.hostId)) {
          hostFiles.set(step.hostId, await snapshotHostFiles(step.hostId, tx));
        }
        const recipe = HOST_RECIPES.find((r) => r.id === step.hostId);
        if (!recipe) throw new Error(`找不到宿主配方 ${step.hostId}`);
        if (step.engine === 'rtk' && recipe.rtkAgent) {
          const r = await configureRtkAgent(recipe.rtkAgent as RtkAgent);
          if (!r.ok) throw new Error(r.message);
          successes.set(step.hostId, { ...(successes.get(step.hostId) ?? {}), rtk: true });
          state.hosts[step.hostId] = {
            ...(state.hosts[step.hostId] ?? {
              id: step.hostId,
              configuredAt: Date.now(),
              configPaths: [],
            }),
            rtkAgent: recipe.rtkAgent,
            rtkConfiguredByUs: true,
            configPaths: recipe.configPaths ?? [],
          };
        } else if (step.engine === 'bili' && recipe.bili?.client) {
          const r = await biliPluginInstall(recipe.bili.client);
          if (!r.ok) throw new Error(r.message);
          successes.set(step.hostId, { ...(successes.get(step.hostId) ?? {}), bili: true });
          state.hosts[step.hostId] = {
            ...(state.hosts[step.hostId] ?? {
              id: step.hostId,
              configuredAt: Date.now(),
              configPaths: [],
            }),
            biliClient: recipe.bili.client,
            biliMode: recipe.bili.mode,
            biliConfiguredByUs: true,
            configPaths: recipe.configPaths ?? [],
          };
        } else {
          throw new Error(`宿主 ${step.hostId} 没有 ${step.engine} 的接入配方`);
        }
        step.state = 'ok';
        step.message = `已接入 ${recipe.name}`;
        continue;
      }
      step.state = 'ok';
      step.message = '无需操作';
    } catch (e) {
      step.state = 'failed';
      step.message = e instanceof Error ? e.message : String(e);
      if (step.kind === 'install-engine') {
        engineFailure = true;
        break;
      }
      const files = step.hostId ? hostFiles.get(step.hostId) : undefined;
      if (step.hostId) {
        const prev = originalHosts.get(step.hostId);
        if (prev) state.hosts[step.hostId] = prev;
        else delete state.hosts[step.hostId];
      }
      if (files?.length) {
        captureAfterHashesFor(files);
        const r = rollbackTransaction({ ...tx, files });
        step.message += r.conflicts.length ? `；有 ${r.conflicts.length} 个文件被用户改动，已跳过覆盖` : '；已回滚该宿主配置';
      }
    }
  }

  if (engineFailure) {
    captureAfterHashes(tx);
    rollbackTransaction(tx);
    scanAndPersist(state);
    return {
      ok: false,
      planId: plan.id,
      message: '引擎安装失败，整份计划已停止；未完成的宿主没有写入。',
      steps: plan.steps,
      scan: await scanOptimizer(),
    };
  }

  captureAfterHashes(tx);
  state.transactions = [...(state.transactions ?? []), tx].slice(-20);
  const finalRtk = await rtkStatus();
  state.engines.rtk = {
    ...(state.engines.rtk ?? {}),
    installedByUs: finalRtk.source === 'ours',
    version: finalRtk.version || state.engines.rtk?.version,
    installedAt: state.engines.rtk?.installedAt,
    method: state.engines.rtk?.method,
  };
  state.engines.bili = state.engines.bili ?? { installedByUs: false };
  saveOptimizerState(state);

  const failed = plan.steps.filter((s) => s.state === 'failed');
  const ok = plan.steps.filter((s) => s.state === 'ok');
  if (failed.length === 0 && ok.length > 0) {
    for (const h of successes.keys()) {
      const rec = state.hosts[h];
      if (rec) rec.configuredAt = Date.now();
    }
    saveOptimizerState(state);
  }

  return {
    ok: failed.length === 0 && ok.length > 0,
    planId: plan.id,
    message: failed.length > 0
      ? `${failed.length} 个步骤失败，已按宿主回滚；${ok.length} 个步骤成功。`
      : ok.length > 0
        ? `已接入 ${new Set(ok.map((s) => s.hostId).filter(Boolean)).size} 个宿主；重启对应应用后生效。`
        : '没有可执行的自动步骤。',
    steps: plan.steps,
    scan: await scanOptimizer(),
  };
}

function scanAndPersist(state: ReturnType<typeof loadOptimizerState>): void {
  state.lastScanAt = Date.now();
  saveOptimizerState(state);
}

export interface RollbackResult {
  ok: boolean;
  message: string;
  steps: PlanStep[];
  scan: OptimizerScan;
}

export async function rollbackOptimizer(): Promise<RollbackResult> {
  const state = loadOptimizerState();
  const steps: PlanStep[] = [];
  for (const rec of Object.values(state.hosts)) {
    if (rec.biliConfiguredByUs && rec.biliClient && rec.biliMode === 'plugin') {
      const r = await biliPluginRemove(rec.biliClient);
      steps.push({
        id: stepId(['rollback', 'bili', rec.id]),
        engine: 'bili',
        hostId: rec.id,
        kind: 'configure-host',
        title: `移除 ${rec.id} 的 bili 插件`,
        detail: r.message,
        risk: 'medium',
        state: r.ok ? 'ok' : 'failed',
        message: r.message,
      });
    }
    if (rec.rtkConfiguredByUs && rec.rtkAgent) {
      const r = await unconfigureRtkAgent(rec.rtkAgent as RtkAgent);
      steps.push({
        id: stepId(['rollback', 'rtk', rec.id]),
        engine: 'rtk',
        hostId: rec.id,
        kind: 'configure-host',
        title: `移除 ${rec.id} 的 RTK hook`,
        detail: r.message,
        risk: 'low',
        state: r.ok ? 'ok' : 'failed',
        message: r.message,
      });
    }
  }

  for (const tx of [...(state.transactions ?? [])].reverse()) {
    const r = rollbackTransaction(tx);
    steps.push({
      id: stepId(['rollback', 'files', tx.id]),
      kind: 'verify',
      title: `恢复配置快照 ${tx.id}`,
      detail: r.conflicts.length
        ? `${r.restored.length} 个文件已恢复，${r.conflicts.length} 个因用户改动跳过`
        : `${r.restored.length} 个文件已恢复`,
      risk: 'low',
      state: r.errors.length ? 'failed' : 'ok',
      message: [...r.conflicts.map((p) => `冲突：${p}`), ...r.errors].slice(0, 6).join(' / '),
    });
  }

  state.hosts = {};
  state.transactions = [];
  saveOptimizerState(state);
  const failed = steps.filter((s) => s.state === 'failed');
  return {
    ok: failed.length === 0,
    message: failed.length ? `回滚完成，但有 ${failed.length} 个步骤失败，请查看详情。` : '已恢复接入前的配置。',
    steps,
    scan: await scanOptimizer(),
  };
}

/** 供服务端 job 使用：从当前扫描重新生成计划，避免前端提交过期计划。 */
export async function applyOptimizerSelection(
  profile: OptimizerProfile,
  hostIds?: string[],
): Promise<ApplyResult> {
  const scan = await scanOptimizer();
  const plan = buildOptimizerPlan(scan, profile, hostIds);
  return applyOptimizerPlan(plan);
}

export function jobFromApply(id: string, plan: OptimizerPlan): OptimizerJob {
  return {
    id,
    kind: 'apply',
    status: 'running',
    startedAt: Date.now(),
    message: '正在执行接入计划…',
    plan,
    steps: plan.steps,
  };
}
