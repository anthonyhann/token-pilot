// 省 token 模块的数据契约
//
// 这一层只描述“能做什么、做了什么、失败了怎么退”，不直接执行命令。
// 真正的安装/接入动作在 engines / apply 层，便于 UI、CLI、测试共用一套口径。

export type OptimizerProfile = 'safe' | 'deep';
export type EngineId = 'rtk' | 'bili';
export type HostKind = 'cli' | 'ide' | 'desktop';
export type HostSupport = 'auto' | 'assisted' | 'unsupported';
export type RiskLevel = 'low' | 'medium' | 'high';
export type StepState = 'pending' | 'running' | 'ok' | 'failed' | 'skipped';

export interface EngineStatus {
  id: EngineId;
  name: string;
  installed: boolean;
  usable: boolean;
  version: string;
  /** ours = token-pilot 安装；foreign = 系统已有；none = 未安装 */
  source: 'ours' | 'foreign' | 'none';
  detail: string;
}

export interface HostRecipe {
  id: string;
  name: string;
  kind: HostKind;
  /** 用于 command -v / where 的二进制名 */
  commands?: string[];
  /** 用户目录下的配置/数据目录，必须用 ~ 开头 */
  paths?: string[];
  /** macOS .app 名称或路径 */
  macApps?: string[];
  /** Windows 常见安装目录（相对 LOCALAPPDATA/APPDATA） */
  winPaths?: string[];
  /** RTK 的 init 目标；没有表示 RTK 不支持 */
  rtkAgent?: string;
  /** bili 的接入方式 */
  bili?: {
    /** plugin = 原生插件；launcher = 需要换启动命令；assisted = 只能引导 */
    mode: 'plugin' | 'launcher' | 'assisted' | 'none';
    client?: string;
    detail: string;
  };
  support: HostSupport;
  risk: RiskLevel;
  detail: string;
  requiresRestart?: boolean;
  /** 接入前需要备份的宿主配置文件/目录 */
  configPaths?: string[];
  /** 默认是否勾选；桌面端默认只勾选低风险项 */
  defaultSelected?: boolean;
}

export interface HostScan {
  id: string;
  name: string;
  kind: HostKind;
  installed: boolean;
  detectedAt?: string;
  version?: string;
  support: HostSupport;
  risk: RiskLevel;
  detail: string;
  requiresRestart?: boolean;
  rtkSupported: boolean;
  rtkConfigured: boolean;
  biliMode: 'plugin' | 'launcher' | 'assisted' | 'none';
  biliClient?: string;
  biliConfigured: boolean;
  selectedByDefault: boolean;
}

export interface PlanStep {
  id: string;
  engine?: EngineId;
  hostId?: string;
  kind: 'install-engine' | 'configure-host' | 'verify' | 'restart' | 'manual';
  title: string;
  detail: string;
  risk: RiskLevel;
  requiresRestart?: boolean;
  requiresAdmin?: boolean;
  command?: string;
  state: StepState;
  message?: string;
}

export interface OptimizerSummary {
  detected: number;
  auto: number;
  assisted: number;
  unsupported: number;
  selected: number;
}

export interface OptimizerScan {
  generatedAt: number;
  engines: EngineStatus[];
  hosts: HostScan[];
  summary: OptimizerSummary;
  /** 当前已由本模块接管的宿主 id */
  managedHostIds: string[];
}

export interface OptimizerPlan {
  id: string;
  createdAt: number;
  profile: OptimizerProfile;
  hostIds: string[];
  engines: EngineStatus[];
  hosts: HostScan[];
  steps: PlanStep[];
  summary: OptimizerSummary;
}

export interface ApplyResult {
  ok: boolean;
  planId: string;
  message: string;
  steps: PlanStep[];
  scan: OptimizerScan;
}

export interface OptimizerJob {
  id: string;
  kind: 'apply' | 'rollback';
  status: 'running' | 'ok' | 'failed';
  startedAt: number;
  finishedAt?: number;
  message: string;
  plan?: OptimizerPlan;
  steps: PlanStep[];
  scan?: OptimizerScan;
}

export interface ManagedHost {
  id: string;
  rtkAgent?: string;
  rtkConfiguredByUs?: boolean;
  biliClient?: string;
  biliMode?: 'plugin' | 'launcher' | 'assisted' | 'none';
  biliConfiguredByUs?: boolean;
  configuredAt: number;
  configPaths: string[];
}

export interface EngineRecord {
  installedByUs: boolean;
  version?: string;
  installedAt?: number;
  method?: string;
}

export interface OptimizerState {
  version: 1;
  engines: Partial<Record<EngineId, EngineRecord>>;
  hosts: Record<string, ManagedHost>;
  transactions?: TransactionRecord[];
  lastScanAt?: number;
}

/** 配置文件快照，事务回滚的最小单位 */
export interface FileSnapshot {
  path: string;
  existed: boolean;
  backupPath?: string;
  beforeHash?: string;
  afterHash?: string;
}

export interface TransactionRecord {
  id: string;
  createdAt: number;
  files: FileSnapshot[];
  note: string;
}
