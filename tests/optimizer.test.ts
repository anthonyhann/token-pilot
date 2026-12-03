// 省 token 模块：计划生成、宿主配方、配置事务回滚
//
// 不跑真实安装：安装/卸载交给上游命令，单测只锁「计划是否正确」和
// 「配置写坏能不能原样退回去」。真实桌面矩阵放到手工验收。

import { test, after } from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, writeFileSync, readFileSync, existsSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { HOST_RECIPES } from '../src/core/optimizer/hosts.ts';
import { isBiliPluginListed } from '../src/core/optimizer/bili.ts';
import type { OptimizerScan } from '../src/core/optimizer/types.ts';

// 必须在动态 import 任何依赖 config.ts 的模块之前隔离 HOME，避免测试写用户真实状态目录。
const TEST_HOME = mkdtempSync(path.join(tmpdir(), 'tp-opt-home-'));
process.env.TOKEN_PILOT_HOME = TEST_HOME;
const { buildOptimizerPlan, resolveOptimizerPath } = await import('../src/core/optimizer/index.ts');
const state = await import('../src/core/optimizer/state.ts');
after(() => rmSync(TEST_HOME, { recursive: true, force: true }));

function scanFixture(): OptimizerScan {
  return {
    generatedAt: Date.now(),
    engines: [
      {
        id: 'rtk',
        name: 'RTK',
        installed: true,
        usable: true,
        version: '1.2.0',
        source: 'foreign',
        detail: '已安装',
      },
      {
        id: 'bili',
        name: 'billion-context',
        installed: false,
        usable: false,
        version: '',
        source: 'none',
        detail: '未安装',
      },
    ],
    hosts: [
      {
        id: 'claude-code',
        name: 'Claude Code',
        kind: 'cli',
        installed: true,
        support: 'auto',
        risk: 'low',
        detail: 'test',
        rtkSupported: true,
        rtkConfigured: false,
        biliMode: 'plugin',
        biliClient: 'claude',
        biliConfigured: false,
        selectedByDefault: true,
      },
      {
        id: 'chatgpt-desktop',
        name: 'ChatGPT Desktop',
        kind: 'desktop',
        installed: true,
        support: 'unsupported',
        risk: 'high',
        detail: 'no seam',
        rtkSupported: false,
        rtkConfigured: false,
        biliMode: 'none',
        biliConfigured: false,
        selectedByDefault: false,
      },
    ],
    summary: { detected: 2, auto: 1, assisted: 0, unsupported: 1, selected: 1 },
    managedHostIds: [],
  };
}

test('宿主配方 id 唯一，自动档必须有至少一种接入方式', () => {
  const ids = new Set<string>();
  for (const h of HOST_RECIPES) {
    assert.ok(!ids.has(h.id), `重复宿主 id: ${h.id}`);
    ids.add(h.id);
    if (h.support === 'auto') {
      assert.ok(h.rtkAgent || h.bili?.mode === 'plugin', `${h.id} 标 auto 但没有自动接入方式`);
    }
  }
});

test('宿主路径统一相对 HOME 解析，不能被进程 cwd 带偏', () => {
  assert.equal(resolveOptimizerPath('.hermes/config.yaml', '/tmp/home'), '/tmp/home/.hermes/config.yaml');
  assert.equal(resolveOptimizerPath('~/.hermes/config.yaml', '/tmp/home'), '/tmp/home/.hermes/config.yaml');
  assert.equal(resolveOptimizerPath('/absolute/config', '/tmp/home'), '/absolute/config');
});

test('计划：缺 bili 时先装引擎，再按宿主接 RTK / bili，不支持宿主不入选', () => {
  const plan = buildOptimizerPlan(scanFixture(), 'safe');
  assert.deepEqual(plan.hostIds, ['claude-code']);
  assert.ok(plan.steps.some((s) => s.kind === 'install-engine' && s.engine === 'bili'));
  assert.ok(plan.steps.some((s) => s.kind === 'configure-host' && s.engine === 'rtk' && s.hostId === 'claude-code'));
  assert.ok(plan.steps.some((s) => s.kind === 'configure-host' && s.engine === 'bili' && s.hostId === 'claude-code'));
  assert.ok(!plan.steps.some((s) => s.hostId === 'chatgpt-desktop'));
  // 安装步骤必须排在宿主配置前
  const installIdx = plan.steps.findIndex((s) => s.kind === 'install-engine' && s.engine === 'bili');
  const configIdx = plan.steps.findIndex((s) => s.kind === 'configure-host' && s.engine === 'bili');
  assert.ok(installIdx >= 0 && configIdx > installIdx);
});

test('计划：没有可自动宿主时明确给出空计划，不伪造步骤', () => {
  const scan = scanFixture();
  scan.hosts = [scan.hosts[1]];
  scan.summary = { detected: 1, auto: 0, assisted: 0, unsupported: 1, selected: 0 };
  const plan = buildOptimizerPlan(scan, 'safe');
  assert.equal(plan.hostIds.length, 0);
  assert.ok(plan.steps.some((s) => s.title.includes('没有可自动适配')));
});

test('稳妥计划只做自动步骤；含引导模式才展示 launcher 提示', () => {
  const scan = scanFixture();
  scan.hosts.push({
    id: 'codex',
    name: 'Codex',
    kind: 'cli',
    installed: true,
    support: 'auto',
    risk: 'medium',
    detail: 'launcher',
    rtkSupported: true,
    rtkConfigured: false,
    biliMode: 'launcher',
    biliClient: 'codex',
    biliConfigured: false,
    selectedByDefault: true,
  });
  const safe = buildOptimizerPlan(scan, 'safe', ['codex']);
  assert.ok(!safe.steps.some((s) => s.kind === 'manual'));
  const deep = buildOptimizerPlan(scan, 'deep', ['codex']);
  assert.ok(deep.steps.some((s) => s.kind === 'manual' && s.hostId === 'codex'));
});

test('bili plugin list：不能把「not installed」误判成已安装', () => {
  assert.equal(isBiliPluginListed('codex  not installed', 'codex'), false);
  assert.equal(isBiliPluginListed('codex  ✓ installed', 'codex'), true);
  assert.equal(isBiliPluginListed('claude  enabled', 'codex'), false);
  assert.equal(
    isBiliPluginListed('claude  installed (MCP only — legacy companion posture; rerun install)', 'claude'),
    false,
    '旧 MCP companion 需要重装成 native block',
  );
});

test('配置事务：文件被命令改写后能恢复到接入前内容', async () => {
  const file = path.join(TEST_HOME, 'host.json');
  writeFileSync(file, '{"before":true}\n', 'utf8');

  const tx = state.beginTransaction('test');
  state.snapshotFile(tx, file);
  writeFileSync(file, '{"after":true}\n', 'utf8');
  state.captureAfterHashes(tx);
  const r = state.rollbackTransaction(tx);

  assert.deepEqual(r.conflicts, []);
  assert.equal(readFileSync(file, 'utf8'), '{"before":true}\n');
  assert.ok(existsSync(file));
});

test('配置事务：原本不存在的文件会被删除，而不是留空文件', async () => {
  const file = path.join(TEST_HOME, 'created.json');

  const tx = state.beginTransaction('test');
  state.snapshotFile(tx, file);
  writeFileSync(file, '{"created":true}\n', 'utf8');
  state.captureAfterHashes(tx);
  state.rollbackTransaction(tx);

  assert.equal(existsSync(file), false);
});
