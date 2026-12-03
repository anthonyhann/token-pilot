// 大日志逐行读取工具
//
// 教训：一个 281MB 的 rollout 直接 readFile + split('\n') 会同时持有
// 整文件字符串、行数组和解析对象；采集器又并发开 32 个文件，4GB 堆会被打爆。
// 这里统一用流式行读取，内存上限降到「单行 + 单文件解析结果」。

import { createReadStream } from 'node:fs';
import { createInterface } from 'node:readline';
import { spawn } from 'node:child_process';

export async function forEachLine(
  file: string,
  onLine: (line: string, lineNo: number) => void,
): Promise<void> {
  const stream = createReadStream(file, { encoding: 'utf8' });
  const rl = createInterface({ input: stream, crlfDelay: Infinity });
  let lineNo = 0;
  try {
    for await (const line of rl) onLine(line, lineNo++);
  } finally {
    rl.close();
    stream.destroy();
  }
}

export async function forEachZstdLine(
  file: string,
  onLine: (line: string, lineNo: number) => void,
): Promise<void> {
  const child = spawn('zstd', ['-dc', file], { stdio: ['ignore', 'pipe', 'pipe'] });
  if (!child.stdout) throw new Error('zstd stdout unavailable');

  const exited = new Promise<void>((resolve, reject) => {
    child.once('error', reject);
    child.once('close', (code) => {
      if (code === 0) resolve();
      else reject(new Error(`zstd exited ${code ?? 'unknown'}`));
    });
  });

  const rl = createInterface({ input: child.stdout, crlfDelay: Infinity });
  let lineNo = 0;
  try {
    for await (const line of rl) onLine(line, lineNo++);
    await exited;
  } finally {
    rl.close();
    child.stdout.destroy();
    try { child.kill(); } catch { /* 已退出 */ }
  }
}
