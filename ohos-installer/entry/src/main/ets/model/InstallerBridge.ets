import { common } from '@kit.AbilityKit';
import { fileIo as fs } from '@kit.CoreFileKit';
import { hilog } from '@kit.PerformanceAnalysisKit';
import native from 'libhm_installer.so';

const DOMAIN = 0x484d;

export interface InstalledGuestItem {
  name: string;
  bundleId: string;
  moduleName: string;
  abilityName: string;
  version: string;
  iconPath?: string;
  category?: string;
  appPath?: string;
  containerUuid?: string;
  removable?: boolean;
}

export interface DeviceStatus {
  connected: boolean;
  addr: string;
  model: string;
  udid: string;
  freeBytes: number;
  versionCode: number;
  hasLauncher: boolean;
  hasRuntime: boolean;
  hasIoscache: boolean;
  hasIossystm?: boolean;
  jbBootstrapInstalled?: boolean;
  installedOsVersion?: string;
  installedOsBuild?: string;
  installedApps: InstalledGuestItem[];
  lastError: string;
}

export interface HuaweiAuthStatus {
  authenticated: boolean;
  userName: string;
  userId: string;
  realName: boolean;
  site: string;
  updatedAtEpoch: number;
}

export interface JobStatus {
  running: boolean;
  kind: string;
  stage: string;
  progress: number;
  done: boolean;
  ok: boolean;
  cancelled?: boolean;
  error: string;
  logs: string[];
}

export interface JailbreakStatus {
  sileoEnabled: boolean;
  tweaksEnabled: boolean;
  bootstrapInstalled: boolean;
  downloadsReady: boolean;
  sileoAppInstalled: boolean;
  localSileoDebReady?: boolean;
}

export interface SimFeatureFlags {
  wallpaperEnabled: boolean;
  widgetsEnabled: boolean;
  deviceModel?: string;
  renderScale?: number;
  assistiveTouchEnabled?: boolean;
  reduceTransparency?: boolean;
  customResolutionEnabled?: boolean;
  customWidth?: number;
  customHeight?: number;
}

export interface InstallerSnapshot {
  initialized: boolean;
  targetBundle: string;
  device: DeviceStatus;
  signingReady: boolean;
  signingSummary: string;
  huaweiAuth: HuaweiAuthStatus;
  pendingAuthUrl: string;
  ioscacheSoReady: boolean;
  templatesReady: boolean;
  bundledVersionCode: number;
  runtimeUpdateAvailable: boolean;
  iossystmUpdateAvailable?: boolean;
  expectedIossystmVersion?: string;
  jailbreak?: JailbreakStatus;
  features?: SimFeatureFlags;
  job: JobStatus;
}

export interface ExportedLogInfo {
  path: string;
  fileName: string;
  sizeBytes: number;
  lineCount: number;
  hdcConnected: boolean;
}

interface NativeEnvelope<T> {
  ok: boolean;
  data?: T;
  error?: string;
}

export const RECOMMENDED_IPSW_TITLE = 'iOS 27.3 (24C69) · iPhone 14 Plus';
export const RECOMMENDED_IPSW_FILENAME = 'iPhone14,8_27.3_24C69_Restore.ipsw';
export const RECOMMENDED_IPSW_URL =
  'https://updates.cdn-apple.com/2026FallFCS/b7ee7ad4-0319-44db-97b7-fdb37260f630/iPhone14,8_27.3_24C69_Restore.ipsw';

export const RECOMMENDED_WATCH_IPSW_TITLE = 'watchOS 27.2 (24S118) · Apple Watch Series 9';
export const RECOMMENDED_WATCH_IPSW_FILENAME = 'Watch7,1_27.2_24S118_Restore.ipsw';
export const RECOMMENDED_WATCH_IPSW_URL =
  'https://updates.cdn-apple.com/2026FallFCS/fullrestores/142-48899/8300757E-0764-4393-ACB8-F3B486BF7D19/Watch7,1_27.2_24S118_Restore.ipsw';

const TEMPLATE_FILES: string[] = [
  'harmonios-unsigned.hap',
  'hmruntime-unsigned.hsp',
  'guest-shell-unsigned.hap',
  'ioscache-shell-unsigned.hsp'
];

function parseEnvelope<T>(raw: string): T {
  const parsed = JSON.parse(raw) as NativeEnvelope<T>;
  if (!parsed.ok) {
    throw new Error(parsed.error || 'Native call failed');
  }
  return parsed.data as T;
}

export async function ensureTemplatesExtracted(context: common.UIAbilityContext): Promise<string> {
  const baseDir = context.getApplicationContext().filesDir;
  const dir = `${baseDir}/templates`;
  try {
    if (!fs.accessSync(dir)) {
      fs.mkdirSync(dir, true);
    }
  } catch (_) {}
  for (const name of TEMPLATE_FILES) {
    const dest = `${dir}/${name}`;
    try {
      const bytes = await context.resourceManager.getRawFileContent(`templates/${name}`);
      let needWrite = true;
      if (fs.accessSync(dest)) {
        const st = fs.statSync(dest);
        if (st.size === bytes.byteLength && bytes.byteLength >= 4096) {
          // Compare head + tail slices so same-size updates are never skipped
          const existing = fs.openSync(dest, fs.OpenMode.READ_ONLY);
          try {
            const headBuf = new ArrayBuffer(1024);
            const tailBuf = new ArrayBuffer(1024);
            fs.readSync(existing.fd, headBuf, { offset: 0, length: 1024 });
            fs.readSync(existing.fd, tailBuf, { offset: st.size - 1024, length: 1024 });
            const h = new Uint8Array(headBuf);
            const t = new Uint8Array(tailBuf);
            let same = true;
            for (let i = 0; i < 1024; i++) {
              if (h[i] !== bytes[i] || t[i] !== bytes[bytes.byteLength - 1024 + i]) {
                same = false;
                break;
              }
            }
            if (same) {
              needWrite = false;
            }
          } finally {
            fs.closeSync(existing);
          }
        }
      }
      if (needWrite) {
        const file = fs.openSync(dest, fs.OpenMode.CREATE | fs.OpenMode.READ_WRITE | fs.OpenMode.TRUNC);
        try {
          fs.writeSync(file.fd, bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength));
        } finally {
          fs.closeSync(file);
        }
        hilog.info(DOMAIN, 'HmInstaller', 'Extracted template %{public}s (%{public}d bytes)', name, bytes.byteLength);
      }
    } catch (err) {
      hilog.warn(DOMAIN, 'HmInstaller', 'Template %{public}s not bundled: %{public}s', name, String(err));
    }
  }
  return dir;
}

export async function initEngine(filesDir: string, templatesDir: string): Promise<InstallerSnapshot> {
  const raw = await native.init(filesDir, templatesDir);
  return parseEnvelope<InstallerSnapshot>(raw);
}

export async function getSnapshotRaw(): Promise<string> {
  return await native.getSnapshot();
}

export function parseSnapshot(raw: string): InstallerSnapshot {
  return parseEnvelope<InstallerSnapshot>(raw);
}

export async function getSnapshot(): Promise<InstallerSnapshot> {
  return parseSnapshot(await getSnapshotRaw());
}

export async function connectHdc(addr: string): Promise<DeviceStatus> {
  const raw = await native.connectHdc(addr);
  return parseEnvelope<DeviceStatus>(raw);
}

export function startHuaweiSign(): void {
  parseEnvelope<Object>(native.startHuaweiSign());
}

export function cancelHuaweiSign(): void {
  parseEnvelope<Object>(native.cancelHuaweiSign());
}

export function cancelJob(): void {
  parseEnvelope<Object>(native.cancelJob());
}

export function startImportIpsw(
  ipswPath: string,
  targetRootDir: string = '',
  targetLabel: string = 'iOS'
): void {
  parseEnvelope<Object>(native.startImportIpsw(ipswPath, targetRootDir, targetLabel));
}

export type UpdateComponentKind =
  'app' | 'runtime' | 'ioscache' | 'iossystm' | 'sysapps' | 'fonts' | 'rootfs';

export interface RootfsTreeEntry {
  name: string;
  path: string;
  hasChildren: boolean;
}

export function startUpdateRuntime(): void {
  parseEnvelope<Object>(native.startUpdateRuntime());
}

export function startUpdateComponent(
  component: UpdateComponentKind,
  ipswPath: string = '',
  selectedPaths: string[] = []
): void {
  const selJson = selectedPaths.length > 0 ? JSON.stringify(selectedPaths) : '';
  parseEnvelope<Object>(native.startUpdateComponent(component, ipswPath, selJson));
}

export async function listRootfsDirs(ipswPath: string, relPath: string = ''): Promise<RootfsTreeEntry[]> {
  const raw = await native.listRootfsDirs(ipswPath, relPath);
  return parseEnvelope<RootfsTreeEntry[]>(raw);
}

export function closeRootfsBrowser(): void {
  try {
    native.closeRootfsBrowser();
  } catch (_) {}
}

export function startFactoryReset(): void {
  parseEnvelope<Object>(native.startFactoryReset());
}

export function startInstallIpa(ipaPath: string, launch: boolean): void {
  parseEnvelope<Object>(native.startInstallIpa(ipaPath, launch));
}

export async function launchApp(moduleName: string, abilityName: string, bundleId: string = ''): Promise<void> {
  const raw = await native.launchApp(moduleName, abilityName, bundleId);
  parseEnvelope<Object>(raw);
}

export async function uninstallApp(
  moduleName: string,
  bundleId: string = '',
  containerUuid: string = ''
): Promise<void> {
  const raw = await native.uninstallApp(moduleName, bundleId, containerUuid);
  parseEnvelope<Object>(raw);
}

export async function exportRecentLogs(outDir: string = ''): Promise<ExportedLogInfo> {
  const raw = await native.exportRecentLogs(outDir);
  return parseEnvelope<ExportedLogInfo>(raw);
}

export function setSileoEnabled(enabled: boolean): void {
  parseEnvelope<Object>(native.setSileoEnabled(enabled));
}

export function setTweaksEnabled(enabled: boolean): void {
  parseEnvelope<Object>(native.setTweaksEnabled(enabled));
}

export function importSileoDeb(debPath: string): void {
  parseEnvelope<Object>(native.importSileoDeb(debPath));
}

export async function setFeatureFlags(
  wallpaperEnabled: boolean,
  widgetsEnabled: boolean,
  deviceModel: string = '',
  renderScale: number = 0.67,
  assistiveTouchEnabled: boolean = true,
  reduceTransparency: boolean = false,
  customResolutionEnabled: boolean = false,
  customWidth: number = 0,
  customHeight: number = 0
): Promise<SimFeatureFlags> {
  const raw = await native.setFeatureFlags(
    wallpaperEnabled,
    widgetsEnabled,
    deviceModel,
    renderScale,
    assistiveTouchEnabled,
    reduceTransparency,
    customResolutionEnabled,
    customWidth,
    customHeight
  );
  return parseEnvelope<SimFeatureFlags>(raw);
}

export async function setActiveVmContext(
  rootDir: string,
  osType: string = 'ios'
): Promise<DeviceStatus> {
  const raw = await native.setActiveVm(rootDir, osType);
  return parseEnvelope<DeviceStatus>(raw);
}

export async function removeVmData(rootDir: string): Promise<string> {
  const raw = await native.removeVmData(rootDir);
  const res = parseEnvelope<Record<string, Object>>(raw);
  return String(res['message'] ?? '');
}

export function formatBytes(bytes: number, unknownLabel: string = 'Unknown'): string {
  if (!bytes || bytes <= 0) {
    return unknownLabel;
  }
  const gb = bytes / (1024 * 1024 * 1024);
  if (gb >= 1) {
    return `${gb.toFixed(1)} GB`;
  }
  const mb = bytes / (1024 * 1024);
  if (mb >= 1) {
    return `${mb.toFixed(1)} MB`;
  }
  const kb = Math.max(1, bytes / 1024);
  return `${kb.toFixed(0)} KB`;
}
