// 省 token 模块的本地状态与文件事务
//
// 约束：
//   - 状态只记录“我们改了什么”，不记录 API Key / 对话内容。
//   - 备份目录 0700，备份文件尽量 0600；配置本身可能含凭据。
//   - 回滚前比对文件哈希；用户中途改过配置时不要用旧备份硬覆盖。

import {
  existsSync,
  mkdirSync,
  readFileSync,
  writeFileSync,
  copyFileSync,
  chmodSync,
  renameSync,
  statSync,
  unlinkSync,
  readdirSync,
  lstatSync,
} from 'node:fs';
import path from 'node:path';
import crypto from 'node:crypto';
import { CONFIG_DIR } from '../config.js';
import type { OptimizerState, TransactionRecord, FileSnapshot } from './types.js';

export const OPTIMIZER_DIR = path.join(CONFIG_DIR, 'optimizer');
export const OPTIMIZER_STATE_PATH = path.join(OPTIMIZER_DIR, 'state.json');
export const OPTIMIZER_BACKUP_DIR = path.join(OPTIMIZER_DIR, 'backups');

const EMPTY_STATE: OptimizerState = { version: 1, engines: {}, hosts: {}, transactions: [] };

export function loadOptimizerState(): OptimizerState {
  try {
    const raw = readFileSync(OPTIMIZER_STATE_PATH, 'utf8');
    const parsed = JSON.parse(raw) as OptimizerState;
    if (parsed?.version === 1 && parsed.engines && parsed.hosts) return parsed;
  } catch {
    /* 首次运行或 JSON 损坏：恢复为空状态，不阻塞主流程 */
  }
  return { ...EMPTY_STATE, engines: {}, hosts: {} };
}

export function saveOptimizerState(state: OptimizerState): void {
  mkdirSync(OPTIMIZER_DIR, { recursive: true, mode: 0o700 });
  const tmp = `${OPTIMIZER_STATE_PATH}.tmp`;
  writeFileSync(tmp, JSON.stringify(state, null, 2) + '\n', { encoding: 'utf8', mode: 0o600 });
  renameSync(tmp, OPTIMIZER_STATE_PATH);
}

function safeHash(file: string): string | undefined {
  try {
    return crypto.createHash('sha256').update(readFileSync(file)).digest('hex');
  } catch {
    return undefined;
  }
}

export function hashFile(file: string): string | undefined {
  return safeHash(file);
}

export function ensureBackupDir(): void {
  mkdirSync(OPTIMIZER_BACKUP_DIR, { recursive: true, mode: 0o700 });
  try { chmodSync(OPTIMIZER_BACKUP_DIR, 0o700); } catch { /* Windows 无 POSIX 权限位 */ }
}

/** 生成一个事务记录，备份文件到 optimizer/backups/<tx>/ */
export function beginTransaction(note: string): TransactionRecord {
  ensureBackupDir();
  const id = `${Date.now()}-${crypto.randomBytes(4).toString('hex')}`;
  mkdirSync(path.join(OPTIMIZER_BACKUP_DIR, id), { recursive: true, mode: 0o700 });
  return { id, createdAt: Date.now(), files: [], note };
}

export function snapshotFile(tx: TransactionRecord, file: string): FileSnapshot {
  const existing = tx.files.find((f) => f.path === file);
  if (existing) return existing;

  const existed = existsSync(file);
  const snap: FileSnapshot = {
    path: file,
    existed,
    beforeHash: existed ? safeHash(file) : undefined,
  };
  if (existed) {
    const backupPath = path.join(OPTIMIZER_BACKUP_DIR, tx.id, `${tx.files.length}-${path.basename(file)}.bak`);
    copyFileSync(file, backupPath);
    try { chmodSync(backupPath, 0o600); } catch { /* Windows */ }
    snap.backupPath = backupPath;
  }
  tx.files.push(snap);
  return snap;
}

/**
 * 备份一个路径；目录则递归备份其中的普通文件（最多 300 个）。
 * 插件目录可能很大，但超过上限的目录交给上游 remove 命令清理，避免回滚拖垮应用。
 */
export function snapshotPath(tx: TransactionRecord, target: string): FileSnapshot[] {
  if (!existsSync(target)) return [snapshotFile(tx, target)];
  try {
    if (lstatSync(target).isDirectory()) {
      const out: FileSnapshot[] = [];
      const walk = (dir: string) => {
        if (out.length >= 300) return;
        let entries: string[] = [];
        try { entries = readdirSync(dir); } catch { return; }
        for (const name of entries) {
          if (out.length >= 300) break;
          const p = path.join(dir, name);
          try {
            const st = lstatSync(p);
            if (st.isDirectory()) walk(p);
            else if (st.isFile()) out.push(snapshotFile(tx, p));
          } catch { /* 权限/竞态：跳过单个文件 */ }
        }
      };
      walk(target);
      return out;
    }
  } catch {
    /* 路径不可读时仍记录它，至少能提示用户 */
  }
  return [snapshotFile(tx, target)];
}

export function captureAfterHashes(tx: TransactionRecord): void {
  for (const f of tx.files) {
    f.afterHash = existsSync(f.path) ? safeHash(f.path) : undefined;
  }
}

export function captureAfterHashesFor(files: FileSnapshot[]): void {
  for (const f of files) {
    f.afterHash = existsSync(f.path) ? safeHash(f.path) : undefined;
  }
}

/**
 * 回滚一个事务。
 * 如果文件在事务后被用户改过（当前 hash != afterHash），跳过并返回冲突，避免覆盖用户新配置。
 */
export function rollbackTransaction(tx: TransactionRecord): { restored: string[]; conflicts: string[]; errors: string[] } {
  const restored: string[] = [];
  const conflicts: string[] = [];
  const errors: string[] = [];
  for (const f of [...tx.files].reverse()) {
    try {
      const current = existsSync(f.path) ? safeHash(f.path) : undefined;
      const expected = f.afterHash ?? f.beforeHash;
      if (expected !== current && (expected !== undefined || current !== undefined)) {
        conflicts.push(f.path);
        continue;
      }
      if (f.existed && f.backupPath && existsSync(f.backupPath)) {
        mkdirSync(path.dirname(f.path), { recursive: true });
        copyFileSync(f.backupPath, f.path);
        try { chmodSync(f.path, statSync(f.backupPath).mode & 0o777); } catch { /* Windows */ }
        restored.push(f.path);
      } else if (!f.existed && existsSync(f.path)) {
        // 原本不存在：删除我们创建的文件；目录不递归删，避免误伤用户内容
        unlinkSync(f.path);
        restored.push(f.path);
      }
    } catch (e) {
      errors.push(`${f.path}: ${e instanceof Error ? e.message : String(e)}`);
    }
  }
  return { restored, conflicts, errors };
}
