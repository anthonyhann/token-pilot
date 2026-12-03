// billion-context 引擎适配层
//
// 只调用上游官方命令：npm 安装、bili plugin install/remove、bili doctor。
// 不在这里手写宿主 JSON/TOML；配置副作用交给上游，token-pilot 负责备份/验证/回滚。

import { execFile } from 'node:child_process';
import { existsSync } from 'node:fs';
import path from 'node:path';
import os from 'node:os';
import { promisify } from 'node:util';
import type { EngineStatus } from './types.js';

const execFileP = promisify(execFile);

export interface BiliRunResult {
  ok: boolean;
  out: string;
  err: string;
}

async function run(
  cmd: string,
  args: string[],
  timeout = 30_000,
): Promise<BiliRunResult> {
  try {
    const r = await execFileP(cmd, args, {
      timeout,
      maxBuffer: 4 * 1024 * 1024,
      env: { ...process.env, NO_COLOR: '1' },
    });
    return { ok: true, out: (r.stdout || '').trim(), err: (r.stderr || '').trim() };
  } catch (e) {
    const err = e as { stdout?: string; stderr?: string; message?: string };
    return { ok: false, out: (err.stdout || '').trim(), err: (err.stderr || err.message || String(e)).trim() };
  }
}

export function biliPath(): string {
  // 不依赖 PATH 也能调用：bili 的推荐安装位置在 ~/.local/bin。
  const local = path.join(os.homedir(), '.local', 'bin', process.platform === 'win32' ? 'bili.cmd' : 'bili');
  return existsSync(local) ? local : 'bili';
}

export async function biliStatus(): Promise<EngineStatus> {
  const p = biliPath();
  const ver = await run(p, ['--version'], 8_000);
  if (!ver.ok) {
    return {
      id: 'bili',
      name: 'billion-context',
      installed: false,
      usable: false,
      version: '',
      source: 'none',
      detail: '未安装',
    };
  }
  const version = (ver.out.split('\n')[0] || '').replace(/^bili\s*/i, '').trim();
  return {
    id: 'bili',
    name: 'billion-context',
    installed: true,
    usable: true,
    version,
    source: 'foreign',
    detail: `已安装 ${version || '（版本未知）'}`,
  };
}

export function nodeSupportsBili(): boolean {
  const major = Number(process.versions.node.split('.')[0]);
  return major >= 20;
}

export async function installBili(): Promise<{ ok: boolean; message: string }> {
  if (!nodeSupportsBili()) {
    return {
      ok: false,
      message: `billion-context 需要 Node.js >= 20；当前 token-pilot 运行在 ${process.version}。请先升级 Node，或只启用 RTK。`,
    };
  }
  const npmCmd = process.platform === 'win32' ? 'npm.cmd' : 'npm';
  const args = process.platform === 'win32'
    ? ['install', '-g', 'billion-context']
    : ['install', '-g', 'billion-context', `--prefix=${path.join(os.homedir(), '.local')}`];
  const r = await run(npmCmd, args, 300_000);
  if (!r.ok) {
    return { ok: false, message: `billion-context 安装失败：${firstLines(r.err, 3) || '未知原因'}` };
  }
  const st = await biliStatus();
  if (!st.installed) {
    return {
      ok: false,
      message: 'npm 安装命令执行了，但 bili 命令仍不可用。请检查 PATH 或重新打开终端后重试。',
    };
  }
  return { ok: true, message: `billion-context 已安装（${st.version || '版本未知'}）` };
}

export async function biliPluginInstall(client: string): Promise<{ ok: boolean; message: string }> {
  const r = await run(biliPath(), ['plugin', 'install', client], 120_000);
  if (!r.ok) {
    return { ok: false, message: `bili plugin install ${client} 失败：${firstLines(r.err || r.out, 3)}` };
  }
  return { ok: true, message: (r.out || `bili 插件已接入 ${client}`).split('\n').slice(0, 3).join(' / ') };
}

export async function biliPluginRemove(client: string): Promise<{ ok: boolean; message: string }> {
  const r = await run(biliPath(), ['plugin', 'remove', client], 120_000);
  if (!r.ok) {
    return { ok: false, message: `bili plugin remove ${client} 失败：${firstLines(r.err || r.out, 3)}` };
  }
  return { ok: true, message: (r.out || `已移除 ${client} 的 bili 插件`).split('\n').slice(0, 3).join(' / ') };
}

export async function biliPluginList(): Promise<{ ok: boolean; out: string; err: string }> {
  return run(biliPath(), ['plugin', 'list'], 30_000);
}

export async function biliDoctor(): Promise<BiliRunResult> {
  return run(biliPath(), ['doctor'], 60_000);
}

export function isBiliPluginListed(listOutput: string, client: string): boolean {
  if (!listOutput) return false;
  const needle = client.toLowerCase();
  return listOutput
    .split('\n')
    .some((line) => {
      const s = line.toLowerCase();
      if (!s.includes(needle)) return false;
      if (/not\s+installed|未安装|disabled|not\s+enabled/.test(s)) return false;
      // Claude 的旧 companion 只装了 MCP，不等于 native block；仍需要重跑 install
      if (/mcp only|legacy companion|companion posture/.test(s)) return false;
      return /(\[ok\]|✓|✔|installed|enabled|\byes\b|已接入|已安装)/i.test(line);
    });
}

function firstLines(s: string, n: number): string {
  return s.split('\n').map((x) => x.trim()).filter(Boolean).slice(0, n).join(' / ').slice(0, 400);
}
