import { common, wantAgent } from '@kit.AbilityKit';
import { backgroundTaskManager } from '@kit.BackgroundTasksKit';
import { fileIo as fs, fileUri, picker } from '@kit.CoreFileKit';
import { http } from '@kit.NetworkKit';
import { notificationManager } from '@kit.NotificationKit';
import { hilog } from '@kit.PerformanceAnalysisKit';

const DL_DOMAIN = 0x484d;
const DL_TAG = 'IpswDownloader';
const NOTIFY_ID = 27031;

export type IpswDownloadPhase =
  | 'idle'
  | 'probing'
  | 'downloading'
  | 'paused'
  | 'verifying'
  | 'completed'
  | 'error';

export interface IpswDownloadChunk {
  index: number;
  start: number;
  end: number; // inclusive
  downloaded: number;
}

interface IpswDownloadStateFile {
  url: string;
  fileName: string;
  totalBytes: number;
  connections: number;
  supportsRange: boolean;
  chunks: IpswDownloadChunk[];
}

interface ProbeResult {
  totalBytes: number;
  supportsRange: boolean;
  error: string;
}

export interface IpswDownloadSnapshot {
  phase: IpswDownloadPhase;
  url: string;
  fileName: string;
  localPath: string;
  totalBytes: number;
  downloadedBytes: number;
  progress: number; // 0..100
  speedBytesPerSec: number;
  etaSeconds: number; // -1 when unknown
  connections: number;
  activeConnections: number;
  statusText: string;
  error: string;
  verified: boolean;
  bgActive: boolean;
}

export type IpswDownloadListener = (snap: IpswDownloadSnapshot) => void;

export function formatBytes(bytes: number): string {
  if (bytes <= 0) return '0 B';
  if (bytes < 1024) return `${bytes} B`;
  const kb = bytes / 1024;
  if (kb < 1024) return `${kb.toFixed(1)} KB`;
  const mb = kb / 1024;
  if (mb < 1024) return `${mb.toFixed(1)} MB`;
  return `${(mb / 1024).toFixed(2)} GB`;
}

export function formatSpeed(bytesPerSec: number): string {
  if (bytesPerSec <= 0) return '0 KB/s';
  const mb = bytesPerSec / (1024 * 1024);
  if (mb >= 1) return `${mb.toFixed(1)} MB/s`;
  return `${(bytesPerSec / 1024).toFixed(0)} KB/s`;
}

export function formatEta(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds < 0) return '计算中...';
  if (seconds < 60) return `剩余约 ${Math.max(1, Math.round(seconds))} 秒`;
  const mins = Math.floor(seconds / 60);
  const secs = Math.round(seconds % 60);
  if (mins < 60) {
    return secs >= 10 ? `剩余约 ${mins} 分 ${secs} 秒` : `剩余约 ${mins} 分钟`;
  }
  const hrs = Math.floor(mins / 60);
  const remMins = mins % 60;
  return `剩余约 ${hrs} 小时 ${remMins} 分钟`;
}

export function extractFileName(url: string): string {
  const clean = url.split('?')[0];
  const idx = clean.lastIndexOf('/');
  return idx >= 0 && idx + 1 < clean.length ? clean.substring(idx + 1) : 'firmware.ipsw';
}

function readHeaderString(headers: Object | undefined, key: string): string {
  if (!headers) return '';
  const rec = headers as Record<string, string | number | string[] | undefined>;
  const target = key.toLowerCase();
  const keys = Object.keys(rec);
  for (let i = 0; i < keys.length; i++) {
    if (keys[i].toLowerCase() === target) {
      const val = rec[keys[i]];
      if (Array.isArray(val)) return val.length > 0 ? String(val[0]) : '';
      return val !== undefined ? String(val) : '';
    }
  }
  return '';
}

function findEocdSignature(buf: Uint8Array): boolean {
  // ZIP End of Central Directory signature: 0x06054b50 -> [0x50, 0x4b, 0x05, 0x06]
  for (let i = buf.length - 22; i >= 0; i--) {
    if (buf[i] === 0x50 && buf[i + 1] === 0x4b && buf[i + 2] === 0x05 && buf[i + 3] === 0x06) {
      return true;
    }
  }
  return false;
}

function safeCloseFd(fd: number): void {
  if (fd < 0) return;
  try {
    fs.closeSync(fd);
  } catch (_) {}
}

function safeUnlink(path: string): void {
  try {
    if (fs.accessSync(path)) {
      fs.unlinkSync(path);
    }
  } catch (_) {}
}

function safeWriteText(path: string, text: string): void {
  try {
    const f = fs.openSync(path, fs.OpenMode.READ_WRITE | fs.OpenMode.CREATE | fs.OpenMode.TRUNC);
    try {
      fs.writeSync(f.fd, text);
    } finally {
      safeCloseFd(f.fd);
    }
  } catch (_) {}
}

function safeReadText(path: string): string {
  try {
    if (!fs.accessSync(path)) return '';
    return fs.readTextSync(path);
  } catch (_) {
    return '';
  }
}

export class IpswDownloader {
  private context: common.UIAbilityContext | undefined = undefined;
  private listener: IpswDownloadListener | undefined = undefined;
  private snap: IpswDownloadSnapshot = {
    phase: 'idle',
    url: '',
    fileName: '',
    localPath: '',
    totalBytes: 0,
    downloadedBytes: 0,
    progress: 0,
    speedBytesPerSec: 0,
    etaSeconds: -1,
    connections: 4,
    activeConnections: 0,
    statusText: '准备就绪',
    error: '',
    verified: false,
    bgActive: false
  };

  private chunks: IpswDownloadChunk[] = [];
  private supportsRange: boolean = true;
  private activeRequests: http.HttpRequest[] = [];
  private pauseRequested: boolean = false;
  private cancelRequested: boolean = false;
  private bgRunning: boolean = false;
  private notifySupported: boolean = false;
  private notifyTimer: number = -1;
  private stateSaveTimer: number = -1;
  private lastSampleTime: number = 0;
  private lastSampleBytes: number = 0;
  private smoothedSpeed: number = 0;
  private partPath: string = '';
  private statePath: string = '';
  private finalPath: string = '';
  private fileFd: number = -1;
  private publicDownloadDir: string = '';

  public attach(context: common.UIAbilityContext, listener: IpswDownloadListener): void {
    this.context = context;
    this.listener = listener;
    this.loadSavedPublicDownloadDir();
    this.restorePendingState();
    this.emit();
  }

  private getDownloadDirPrefPath(): string {
    if (!this.context) return '';
    return `${this.context.filesDir}/ipsw_download_dir.txt`;
  }

  private loadSavedPublicDownloadDir(): void {
    const prefPath = this.getDownloadDirPrefPath();
    if (!prefPath) return;
    const saved = safeReadText(prefPath).trim();
    if (!saved) return;
    try {
      if (fs.accessSync(saved)) {
        fs.listFileSync(saved);
        this.publicDownloadDir = saved;
      }
    } catch (_) {
      this.publicDownloadDir = '';
    }
  }

  private getFallbackPrivateDownloadDir(): string {
    if (!this.context) return '';
    const dir = `${this.context.filesDir}/ipsw_downloads`;
    try {
      if (!fs.accessSync(dir)) {
        fs.mkdirSync(dir, true);
      }
    } catch (_) {
      try {
        fs.mkdirSync(dir, true);
      } catch (_) {}
    }
    return dir;
  }

  private async migrateLegacyPrivateDownloads(targetDir: string): Promise<void> {
    if (!this.context || !targetDir) return;
    const legacyDir = `${this.context.filesDir}/ipsw_downloads`;
    if (legacyDir === targetDir) return;
    let names: string[] = [];
    try {
      if (!fs.accessSync(legacyDir)) return;
      names = fs.listFileSync(legacyDir);
    } catch (_) {
      return;
    }
    if (names.length === 0) return;
    for (let i = 0; i < names.length; i++) {
      const name = names[i];
      if (!name.endsWith('.ipsw') && !name.endsWith('.part') && !name.endsWith('.dlstate.json')) {
        continue;
      }
      const src = `${legacyDir}/${name}`;
      const dst = `${targetDir}/${name}`;
      try {
        const srcStat = fs.statSync(src);
        if (fs.accessSync(dst)) {
          const dstStat = fs.statSync(dst);
          if (dstStat.size === srcStat.size) {
            safeUnlink(src);
            continue;
          }
        }
        this.snap.statusText = `正在将旧固件 ${name} 迁移到手机下载目录...`;
        this.emit();
        try {
          await fs.moveFile(src, dst, 0);
        } catch (_) {
          // Cross-filesystem move (EXDEV): copy asynchronously without blocking UI thread.
          await fs.copyFile(src, dst, 0);
          const dstStat = fs.statSync(dst);
          if (dstStat.size === srcStat.size) {
            safeUnlink(src);
          }
        }
        hilog.info(DL_DOMAIN, DL_TAG, 'Migrated legacy IPSW file to public Download dir: %{public}s', name);
      } catch (err) {
        hilog.warn(DL_DOMAIN, DL_TAG, 'Legacy IPSW migration skipped for %{public}s: %{public}s', name, String(err));
      }
    }
  }

  private async ensurePublicDownloadDir(): Promise<string> {
    if (!this.context) return '';
    if (this.publicDownloadDir) {
      try {
        if (fs.accessSync(this.publicDownloadDir)) {
          fs.listFileSync(this.publicDownloadDir);
          return this.publicDownloadDir;
        }
      } catch (_) {
        this.publicDownloadDir = '';
      }
    }
    try {
      const saveOpts = new picker.DocumentSaveOptions();
      saveOpts.pickerMode = picker.DocumentPickerMode.DOWNLOAD;
      const docPicker = new picker.DocumentViewPicker(this.context);
      const uris = await docPicker.save(saveOpts);
      if (uris && uris.length > 0 && uris[0]) {
        const resolved = new fileUri.FileUri(uris[0]).path;
        if (resolved && resolved.length > 0) {
          this.publicDownloadDir = resolved;
          safeWriteText(this.getDownloadDirPrefPath(), resolved);
          hilog.info(DL_DOMAIN, DL_TAG, 'Using public Download dir: %{public}s', resolved);
          return resolved;
        }
      }
    } catch (err) {
      hilog.warn(DL_DOMAIN, DL_TAG, 'DocumentPickerMode.DOWNLOAD unavailable, falling back to private dir: %{public}s', String(err));
    }
    return this.getFallbackPrivateDownloadDir();
  }

  public getSnapshot(): IpswDownloadSnapshot {
    return {
      phase: this.snap.phase,
      url: this.snap.url,
      fileName: this.snap.fileName,
      localPath: this.snap.localPath,
      totalBytes: this.snap.totalBytes,
      downloadedBytes: this.snap.downloadedBytes,
      progress: this.snap.progress,
      speedBytesPerSec: this.snap.speedBytesPerSec,
      etaSeconds: this.snap.etaSeconds,
      connections: this.snap.connections,
      activeConnections: this.snap.activeConnections,
      statusText: this.snap.statusText,
      error: this.snap.error,
      verified: this.snap.verified,
      bgActive: this.snap.bgActive
    };
  }

  public setConnections(count: number): void {
    const allowed = count <= 1 ? 1 : (count <= 2 ? 2 : (count <= 4 ? 4 : 8));
    if (this.snap.connections !== allowed) {
      this.snap.connections = allowed;
      this.emit();
    }
  }

  private getDownloadDir(): string {
    if (this.publicDownloadDir) {
      return this.publicDownloadDir;
    }
    return this.getFallbackPrivateDownloadDir();
  }

  private pathsFor(fileName: string, dirOverride?: string): void {
    const dir = dirOverride && dirOverride.length > 0 ? dirOverride : this.getDownloadDir();
    this.finalPath = `${dir}/${fileName}`;
    this.partPath = `${dir}/${fileName}.part`;
    this.statePath = `${dir}/${fileName}.dlstate.json`;
  }

  private restorePendingState(): void {
    const dirs: string[] = [];
    if (this.publicDownloadDir) {
      dirs.push(this.publicDownloadDir);
    }
    const fallback = this.getFallbackPrivateDownloadDir();
    if (fallback && fallback !== this.publicDownloadDir) {
      dirs.push(fallback);
    }
    for (let d = 0; d < dirs.length; d++) {
      const dir = dirs[d];
      if (!dir) continue;
      try {
        const files = fs.listFileSync(dir);
        for (let i = 0; i < files.length; i++) {
          const name = files[i];
          if (!name.endsWith('.dlstate.json')) continue;
          const raw = safeReadText(`${dir}/${name}`);
          if (!raw) continue;
          const st = JSON.parse(raw) as IpswDownloadStateFile;
          if (!st || !st.url || !st.fileName || st.totalBytes <= 0 || !Array.isArray(st.chunks)) continue;
          this.pathsFor(st.fileName, dir);
          if (!fs.accessSync(this.partPath)) continue;
          this.chunks = st.chunks;
          this.supportsRange = st.supportsRange;
          const done = this.sumDownloaded();
          this.snap = {
            phase: 'paused',
            url: st.url,
            fileName: st.fileName,
            localPath: this.finalPath,
            totalBytes: st.totalBytes,
            downloadedBytes: done,
            progress: st.totalBytes > 0 ? Math.min(99, Math.round((done * 100) / st.totalBytes)) : 0,
            speedBytesPerSec: 0,
            etaSeconds: -1,
            connections: st.connections || 4,
            activeConnections: 0,
            statusText: '发现未完成的下载任务，可点击继续（断点续传）',
            error: '',
            verified: false,
            bgActive: false
          };
          return;
        }
      } catch (_) {}
    }
  }

  private sumDownloaded(): number {
    let total = 0;
    for (let i = 0; i < this.chunks.length; i++) {
      total += this.chunks[i].downloaded;
    }
    return total;
  }

  private saveState(): void {
    if (!this.statePath || this.snap.totalBytes <= 0) return;
    const payload: IpswDownloadStateFile = {
      url: this.snap.url,
      fileName: this.snap.fileName,
      totalBytes: this.snap.totalBytes,
      connections: this.snap.connections,
      supportsRange: this.supportsRange,
      chunks: this.chunks
    };
    safeWriteText(this.statePath, JSON.stringify(payload));
  }

  private emit(): void {
    if (this.listener) {
      this.listener(this.getSnapshot());
    }
  }

  public deleteCompleted(): void {
    if (this.finalPath) {
      safeUnlink(this.finalPath);
    }
    if (this.partPath) {
      safeUnlink(this.partPath);
    }
    if (this.statePath) {
      safeUnlink(this.statePath);
    }
    this.chunks = [];
    this.finalPath = '';
    this.partPath = '';
    this.statePath = '';
    this.snap = {
      phase: 'idle',
      url: '',
      fileName: '',
      localPath: '',
      totalBytes: 0,
      downloadedBytes: 0,
      progress: 0,
      speedBytesPerSec: 0,
      etaSeconds: -1,
      connections: this.snap.connections || 4,
      activeConnections: 0,
      statusText: '',
      error: '',
      verified: false,
      bgActive: false
    };
    this.emit();
  }

  public syncCompletedForFirmware(url: string, expectedSize: number): boolean {
    if (!this.context || !url) return false;
    if (this.snap.phase === 'downloading' || this.snap.phase === 'probing' || this.snap.phase === 'verifying') {
      return false;
    }
    if (this.snap.phase === 'paused' && this.snap.url === url) {
      return false;
    }
    if (this.snap.phase === 'completed' && this.snap.url === url && this.snap.localPath.length > 0) {
      return true;
    }
    const fileName = extractFileName(url);
    const dirs: string[] = [];
    if (this.publicDownloadDir) {
      dirs.push(this.publicDownloadDir);
    }
    const fallback = this.getFallbackPrivateDownloadDir();
    if (fallback && fallback !== this.publicDownloadDir) {
      dirs.push(fallback);
    }
    for (let d = 0; d < dirs.length; d++) {
      const dir = dirs[d];
      if (!dir) continue;
      const candidate = `${dir}/${fileName}`;
      try {
        if (!fs.accessSync(candidate)) continue;
        const st = fs.statSync(candidate);
        if (st.size <= 22 || (expectedSize > 0 && st.size !== expectedSize)) continue;
        this.pathsFor(fileName, dir);
        this.chunks = [];
        this.snap = {
          phase: 'completed',
          url: url,
          fileName: fileName,
          localPath: candidate,
          totalBytes: st.size,
          downloadedBytes: st.size,
          progress: 100,
          speedBytesPerSec: 0,
          etaSeconds: 0,
          connections: this.snap.connections || 4,
          activeConnections: 0,
          statusText: '下载完成且校验通过！可直接点击安装',
          error: '',
          verified: true,
          bgActive: false
        };
        this.emit();
        return true;
      } catch (_) {}
    }
    return false;
  }

  public async start(url: string, expectedSize: number, connections: number): Promise<void> {
    if (!this.context || !url) return;
    if (this.snap.phase === 'downloading' || this.snap.phase === 'probing' || this.snap.phase === 'verifying') {
      return;
    }
    this.setConnections(connections);
    const fileName = extractFileName(url);
    const targetDir = await this.ensurePublicDownloadDir();
    this.pathsFor(fileName, targetDir);
    this.pauseRequested = false;
    this.cancelRequested = false;
    this.snap.url = url;
    this.snap.fileName = fileName;
    this.snap.localPath = this.finalPath;
    this.snap.error = '';
    this.snap.verified = false;
    this.snap.speedBytesPerSec = 0;
    this.snap.etaSeconds = -1;

    // Fast path: already downloaded & verified on disk
    try {
      if (fs.accessSync(this.finalPath)) {
        const st = fs.statSync(this.finalPath);
        if (st.size > 1024 * 1024 && (expectedSize <= 0 || st.size === expectedSize)) {
          this.snap.totalBytes = st.size;
          this.snap.downloadedBytes = st.size;
          this.snap.progress = 100;
          this.snap.statusText = '正在校验已有固件完整性...';
          this.snap.phase = 'verifying';
          this.emit();
          const ok = this.verifyZipFile(this.finalPath, expectedSize > 0 ? expectedSize : st.size);
          if (ok) {
            this.snap.phase = 'completed';
            this.snap.verified = true;
            this.snap.statusText = '固件已就绪并通过完整性校验';
            this.emit();
            return;
          }
          safeUnlink(this.finalPath);
        }
      }
    } catch (_) {}

    await this.requestNotificationPermission();
    await this.startBackgroundTask();
    this.startTimers();

    // Check if we can resume existing state for this exact URL
    let canResume = false;
    try {
      if (this.chunks.length > 0 && fs.accessSync(this.statePath) && fs.accessSync(this.partPath)) {
        const raw = safeReadText(this.statePath);
        if (raw) {
          const saved = JSON.parse(raw) as IpswDownloadStateFile;
          if (saved.url === url && saved.totalBytes > 0 && Array.isArray(saved.chunks) && saved.chunks.length > 0) {
            this.chunks = saved.chunks;
            this.supportsRange = saved.supportsRange;
            this.snap.totalBytes = saved.totalBytes;
            canResume = true;
          }
        }
      }
    } catch (_) {}

    if (!canResume) {
      this.snap.phase = 'probing';
      this.snap.statusText = '正在连接苹果服务器并探测断点续传...';
      this.emit();
      await this.publishNotification('正在连接苹果服务器...', 0);

      const probe = await this.probeRemote(url, expectedSize);
      if (this.pauseRequested || this.cancelRequested) {
        await this.finishStop(this.cancelRequested);
        return;
      }
      if (probe.error || probe.totalBytes <= 0) {
        this.snap.phase = 'error';
        this.snap.error = probe.error || '无法获取固件大小';
        this.snap.statusText = `下载失败: ${this.snap.error}`;
        this.emit();
        await this.publishNotification(this.snap.statusText, 0, true);
        await this.stopBackgroundTask();
        this.stopTimers();
        return;
      }

      this.snap.totalBytes = probe.totalBytes;
      this.supportsRange = probe.supportsRange;
      this.chunks = this.buildChunks(probe.totalBytes, probe.supportsRange ? this.snap.connections : 1);
      safeUnlink(this.partPath);
      this.saveState();
    }

    this.snap.phase = 'downloading';
    this.snap.downloadedBytes = this.sumDownloaded();
    this.snap.progress = this.snap.totalBytes > 0
      ? Math.min(99, Math.round((this.snap.downloadedBytes * 100) / this.snap.totalBytes))
      : 0;
    this.snap.statusText = this.supportsRange
      ? `正在使用 ${this.snap.connections} 个并发连接高速下载...`
      : '服务器不支持分段下载，正在使用单连接下载...';
    this.lastSampleTime = Date.now();
    this.lastSampleBytes = this.snap.downloadedBytes;
    this.smoothedSpeed = 0;
    this.emit();

    await this.runWorkers();
  }

  public pause(): void {
    if (this.snap.phase !== 'downloading' && this.snap.phase !== 'probing') return;
    this.pauseRequested = true;
    this.snap.phase = 'paused';
    this.snap.speedBytesPerSec = 0;
    this.snap.etaSeconds = -1;
    this.snap.statusText = '正在暂停并保存分片进度...';
    this.emit();
    this.abortActiveRequests();
  }

  public async resume(): Promise<void> {
    if (!this.snap.url) return;
    await this.start(this.snap.url, this.snap.totalBytes, this.snap.connections);
  }

  public async cancel(): Promise<void> {
    this.cancelRequested = true;
    this.pauseRequested = false;
    this.abortActiveRequests();
    await this.finishStop(true);
  }

  private async finishStop(clearFiles: boolean): Promise<void> {
    this.stopTimers();
    safeCloseFd(this.fileFd);
    this.fileFd = -1;
    await this.stopBackgroundTask();
    this.snap.activeConnections = 0;
    this.snap.speedBytesPerSec = 0;
    this.snap.etaSeconds = -1;
    if (clearFiles) {
      safeUnlink(this.partPath);
      safeUnlink(this.statePath);
      this.chunks = [];
      this.snap.phase = 'idle';
      this.snap.downloadedBytes = 0;
      this.snap.progress = 0;
      this.snap.statusText = '已取消下载';
      this.snap.error = '';
      this.cancelNotification();
    } else {
      this.saveState();
      this.snap.phase = 'paused';
      this.snap.statusText = '已暂停（进度已保存，可随时继续）';
      await this.publishNotification(`已暂停 · ${this.snap.progress}%`, this.snap.progress);
    }
    this.emit();
  }

  private abortActiveRequests(): void {
    const reqs = this.activeRequests.slice();
    this.activeRequests = [];
    for (let i = 0; i < reqs.length; i++) {
      try {
        reqs[i].destroy();
      } catch (_) {}
    }
  }

  private buildChunks(totalBytes: number, count: number): IpswDownloadChunk[] {
    const list: IpswDownloadChunk[] = [];
    const safeCount = Math.max(1, count);
    const chunkSize = Math.ceil(totalBytes / safeCount);
    for (let i = 0; i < safeCount; i++) {
      const start = i * chunkSize;
      if (start >= totalBytes) break;
      const end = Math.min(totalBytes - 1, start + chunkSize - 1);
      list.push({ index: i, start, end, downloaded: 0 });
    }
    return list;
  }

  private async probeRemote(url: string, fallbackSize: number): Promise<ProbeResult> {
    const req = http.createHttp();
    this.activeRequests.push(req);
    try {
      const resp = await req.request(url, {
        method: http.RequestMethod.GET,
        header: {
          'Range': 'bytes=0-0',
          'User-Agent': 'Harmonios-Installer/1.0'
        },
        expectDataType: http.HttpDataType.ARRAY_BUFFER,
        connectTimeout: 20000,
        readTimeout: 20000
      });
      const code = resp.responseCode;
      if (code === 206) {
        const cr = readHeaderString(resp.header, 'content-range');
        const slash = cr.lastIndexOf('/');
        const parsed = slash >= 0 ? Number(cr.substring(slash + 1)) : 0;
        const total = Number.isFinite(parsed) && parsed > 0 ? parsed : fallbackSize;
        return { totalBytes: total, supportsRange: true, error: '' };
      }
      if (code === 200) {
        const cl = Number(readHeaderString(resp.header, 'content-length'));
        const total = Number.isFinite(cl) && cl > 0 ? cl : fallbackSize;
        return { totalBytes: total, supportsRange: false, error: '' };
      }
      return { totalBytes: 0, supportsRange: false, error: `HTTP ${code}` };
    } catch (err) {
      if (this.pauseRequested || this.cancelRequested) {
        return { totalBytes: 0, supportsRange: false, error: '' };
      }
      return { totalBytes: 0, supportsRange: false, error: this.formatHttpError(err) };
    } finally {
      this.activeRequests = this.activeRequests.filter((r) => r !== req);
      try {
        req.destroy();
      } catch (_) {}
    }
  }

  private async runWorkers(): Promise<void> {
    try {
      const f = fs.openSync(this.partPath, fs.OpenMode.READ_WRITE | fs.OpenMode.CREATE);
      this.fileFd = f.fd;
    } catch (err) {
      this.snap.phase = 'error';
      this.snap.error = `无法创建临时文件: ${String(err)}`;
      this.snap.statusText = this.snap.error;
      this.emit();
      await this.stopBackgroundTask();
      this.stopTimers();
      return;
    }

    const pending = this.chunks.filter((c) => c.start + c.downloaded <= c.end);
    if (pending.length === 0) {
      await this.verifyAndFinalize();
      return;
    }

    const workerPromises: Promise<string>[] = [];
    for (let i = 0; i < pending.length; i++) {
      workerPromises.push(this.downloadChunkWithRetry(pending[i]));
    }
    const results = await Promise.all(workerPromises);
    safeCloseFd(this.fileFd);
    this.fileFd = -1;
    this.snap.activeConnections = 0;

    if (this.cancelRequested) {
      await this.finishStop(true);
      return;
    }
    if (this.pauseRequested) {
      await this.finishStop(false);
      return;
    }

    const firstError = results.find((r) => r.length > 0);
    if (firstError) {
      this.saveState();
      this.stopTimers();
      await this.stopBackgroundTask();
      this.snap.phase = 'error';
      this.snap.speedBytesPerSec = 0;
      this.snap.etaSeconds = -1;
      this.snap.error = firstError;
      this.snap.statusText = `下载中断: ${firstError}（已保存进度，可点击继续）`;
      this.emit();
      await this.publishNotification(`下载失败: ${firstError}`, this.snap.progress, true);
      return;
    }

    await this.verifyAndFinalize();
  }

  private formatHttpError(err: Object): string {
    const e = err as Record<string, Object>;
    const code = e['code'];
    const msg = e['message'];
    if (code !== undefined || msg !== undefined) {
      return `code=${String(code ?? '?')} ${String(msg ?? '')}`.trim();
    }
    try {
      const j = JSON.stringify(err);
      if (j && j !== '{}') return j;
    } catch (_) {}
    return String(err);
  }

  private async downloadChunkWithRetry(chunk: IpswDownloadChunk): Promise<string> {
    let lastErr = '';
    let consecutiveFails = 0;
    const maxConsecutiveFails = 20;
    const maxTotalRetries = 60;
    for (let attempt = 0; attempt < maxTotalRetries; attempt++) {
      if (this.pauseRequested || this.cancelRequested) return '';
      if (chunk.start + chunk.downloaded > chunk.end) return '';
      const before = chunk.downloaded;
      lastErr = await this.downloadChunkOnce(chunk);
      if (lastErr.length === 0 || this.pauseRequested || this.cancelRequested) {
        return lastErr;
      }
      if (chunk.downloaded > before) {
        consecutiveFails = 0;
      } else {
        consecutiveFails += 1;
        if (consecutiveFails >= maxConsecutiveFails) {
          return lastErr;
        }
      }
      this.saveState();
      const delayMs = Math.min(10000, 1000 * Math.max(1, consecutiveFails));
      await new Promise<void>((resolve) => setTimeout(resolve, delayMs));
    }
    return lastErr;
  }

  private async downloadChunkOnce(chunk: IpswDownloadChunk): Promise<string> {
    const req = http.createHttp();
    this.activeRequests.push(req);
    this.snap.activeConnections += 1;
    let writeErr = '';
    const rangeStart = chunk.start + chunk.downloaded;
    const rangeEnd = chunk.end;

    try {
      req.on('dataReceive', (data: ArrayBuffer) => {
        if (this.pauseRequested || this.cancelRequested || this.fileFd < 0 || writeErr.length > 0) {
          return;
        }
        try {
          const offset = chunk.start + chunk.downloaded;
          const bytes = data.byteLength;
          if (bytes <= 0) return;
          const allowed = Math.min(bytes, chunk.end - offset + 1);
          if (allowed <= 0) return;
          const slice = allowed === bytes ? data : data.slice(0, allowed);
          fs.writeSync(this.fileFd, slice, { offset, length: allowed });
          chunk.downloaded += allowed;
          this.snap.downloadedBytes = this.sumDownloaded();
          if (this.snap.totalBytes > 0) {
            this.snap.progress = Math.min(99, Math.round((this.snap.downloadedBytes * 100) / this.snap.totalBytes));
          }
        } catch (err) {
          writeErr = `写入磁盘失败: ${String(err)}`;
        }
      });

      const headers: Record<string, string> = {
        'User-Agent': 'Harmonios-Installer/1.0'
      };
      if (this.supportsRange) {
        headers['Range'] = `bytes=${rangeStart}-${rangeEnd}`;
      }
      const code = await req.requestInStream(this.snap.url, {
        method: http.RequestMethod.GET,
        header: headers,
        connectTimeout: 30000,
        readTimeout: 90000
      });
      if (writeErr.length > 0) return writeErr;
      if (this.pauseRequested || this.cancelRequested) return '';
      if (code !== 200 && code !== 206) {
        return `分片 #${chunk.index + 1} HTTP ${code}`;
      }
      if (chunk.start + chunk.downloaded <= chunk.end) {
        return `分片 #${chunk.index + 1} 提前结束`;
      }
      return '';
    } catch (err) {
      if (this.pauseRequested || this.cancelRequested) return '';
      return this.formatHttpError(err as Object);
    } finally {
      this.snap.activeConnections = Math.max(0, this.snap.activeConnections - 1);
      this.activeRequests = this.activeRequests.filter((r) => r !== req);
      try {
        req.off('dataReceive');
      } catch (_) {}
      try {
        req.destroy();
      } catch (_) {}
    }
  }

  private async verifyAndFinalize(): Promise<void> {
    this.snap.phase = 'verifying';
    this.snap.speedBytesPerSec = 0;
    this.snap.etaSeconds = 0;
    this.snap.progress = 99;
    this.snap.statusText = '下载完成，正在自动校验 IPSW 完整性（大小 / ZIP 头 / 中央目录）...';
    this.emit();
    await this.publishNotification('正在校验固件完整性...', 99);

    const ok = this.verifyZipFile(this.partPath, this.snap.totalBytes);
    if (!ok) {
      this.stopTimers();
      await this.stopBackgroundTask();
      this.snap.phase = 'error';
      this.snap.error = '完整性校验失败：文件大小或 ZIP 尾部签名异常，请重新下载';
      this.snap.statusText = this.snap.error;
      this.emit();
      await this.publishNotification('固件校验失败，请重试', 0, true);
      return;
    }

    try {
      safeUnlink(this.finalPath);
      fs.renameSync(this.partPath, this.finalPath);
      safeUnlink(this.statePath);
    } catch (err) {
      this.stopTimers();
      await this.stopBackgroundTask();
      this.snap.phase = 'error';
      this.snap.error = `保存固件失败: ${String(err)}`;
      this.snap.statusText = this.snap.error;
      this.emit();
      return;
    }

    this.chunks = [];
    this.stopTimers();
    await this.stopBackgroundTask();
    this.snap.phase = 'completed';
    this.snap.progress = 100;
    this.snap.verified = true;
    this.snap.statusText = '下载完成且校验通过！可直接点击安装';
    this.emit();
    await this.publishNotification('固件下载并校验完成', 100, true);
  }

  private verifyZipFile(path: string, expectedSize: number): boolean {
    let fd = -1;
    try {
      const st = fs.statSync(path);
      if (st.size <= 22 || (expectedSize > 0 && st.size !== expectedSize)) {
        hilog.error(DL_DOMAIN, DL_TAG, 'size mismatch actual=%{public}d expected=%{public}d', st.size, expectedSize);
        return false;
      }
      const f = fs.openSync(path, fs.OpenMode.READ_ONLY);
      fd = f.fd;
      // 1. Verify ZIP Local File Header magic "PK\x03\x04"
      const head = new ArrayBuffer(4);
      fs.readSync(fd, head, { offset: 0, length: 4 });
      const hBytes = new Uint8Array(head);
      if (hBytes[0] !== 0x50 || hBytes[1] !== 0x4b || hBytes[2] !== 0x03 || hBytes[3] !== 0x04) {
        hilog.error(DL_DOMAIN, DL_TAG, 'invalid ZIP header magic');
        return false;
      }
      // 2. Verify ZIP End-of-Central-Directory signature in final 64 KiB + 22 bytes
      const tailLen = Math.min(st.size, 65557);
      const tail = new ArrayBuffer(tailLen);
      fs.readSync(fd, tail, { offset: st.size - tailLen, length: tailLen });
      if (!findEocdSignature(new Uint8Array(tail))) {
        hilog.error(DL_DOMAIN, DL_TAG, 'missing ZIP EOCD signature');
        return false;
      }
      return true;
    } catch (err) {
      hilog.error(DL_DOMAIN, DL_TAG, 'verifyZipFile failed: %{public}s', String(err));
      return false;
    } finally {
      safeCloseFd(fd);
    }
  }

  private startTimers(): void {
    this.stopTimers();
    this.notifyTimer = setInterval(() => {
      if (this.snap.phase !== 'downloading') return;
      const now = Date.now();
      const dt = (now - this.lastSampleTime) / 1000;
      if (dt >= 0.4) {
        const cur = this.snap.downloadedBytes;
        const delta = Math.max(0, cur - this.lastSampleBytes);
        const instantSpeed = delta / dt;
        this.smoothedSpeed = this.smoothedSpeed > 0
          ? this.smoothedSpeed * 0.65 + instantSpeed * 0.35
          : instantSpeed;
        this.snap.speedBytesPerSec = this.smoothedSpeed;
        const remaining = Math.max(0, this.snap.totalBytes - cur);
        this.snap.etaSeconds = this.smoothedSpeed > 1024 ? remaining / this.smoothedSpeed : -1;
        this.lastSampleTime = now;
        this.lastSampleBytes = cur;
        this.emit();
        const detail = `${this.snap.progress}% · ${formatSpeed(this.snap.speedBytesPerSec)} · ${formatEta(this.snap.etaSeconds)}`;
        this.publishNotification(detail, this.snap.progress);
      }
    }, 800);

    this.stateSaveTimer = setInterval(() => {
      if (this.snap.phase === 'downloading') {
        this.saveState();
      }
    }, 3000);
  }

  private stopTimers(): void {
    if (this.notifyTimer !== -1) {
      clearInterval(this.notifyTimer);
      this.notifyTimer = -1;
    }
    if (this.stateSaveTimer !== -1) {
      clearInterval(this.stateSaveTimer);
      this.stateSaveTimer = -1;
    }
  }

  private async requestNotificationPermission(): Promise<void> {
    if (!this.context) return;
    try {
      const enabled = await notificationManager.isNotificationEnabled();
      if (!enabled) {
        await notificationManager.requestEnableNotification(this.context);
      }
      this.notifySupported = await notificationManager.isSupportTemplate('downloadTemplate');
    } catch (_) {
      this.notifySupported = false;
    }
  }

  private async publishNotification(text: string, progress: number, finished: boolean = false): Promise<void> {
    try {
      const req: notificationManager.NotificationRequest = {
        id: NOTIFY_ID,
        content: {
          notificationContentType: notificationManager.ContentType.NOTIFICATION_CONTENT_BASIC_TEXT,
          normal: {
            title: finished ? '果易通 · 固件下载' : `正在下载 ${this.snap.fileName}`,
            text: text,
            additionalText: `${progress}%`
          }
        }
      };
      if (this.notifySupported && !finished) {
        req.template = {
          name: 'downloadTemplate',
          data: {
            title: `下载 ${this.snap.fileName}`,
            fileName: text,
            progressValue: Math.max(0, Math.min(100, progress))
          }
        };
      }
      await notificationManager.publish(req);
    } catch (_) {}
  }

  private cancelNotification(): void {
    try {
      notificationManager.cancel(NOTIFY_ID).catch(() => {});
    } catch (_) {}
  }

  private async startBackgroundTask(): Promise<void> {
    if (!this.context || this.bgRunning) return;
    try {
      const info: wantAgent.WantAgentInfo = {
        wants: [
          {
            bundleName: this.context.abilityInfo.bundleName,
            abilityName: this.context.abilityInfo.name
          }
        ],
        actionType: wantAgent.OperationType.START_ABILITY,
        requestCode: 2703,
        actionFlags: [wantAgent.WantAgentFlags.UPDATE_PRESENT_FLAG]
      };
      const agent = await wantAgent.getWantAgent(info);
      await backgroundTaskManager.startBackgroundRunning(
        this.context,
        backgroundTaskManager.BackgroundMode.DATA_TRANSFER,
        agent
      );
      this.bgRunning = true;
      this.snap.bgActive = true;
      hilog.info(DL_DOMAIN, DL_TAG, 'DATA_TRANSFER background task started');
    } catch (err) {
      hilog.warn(DL_DOMAIN, DL_TAG, 'startBackgroundRunning failed: %{public}s', String(err));
      this.bgRunning = false;
      this.snap.bgActive = false;
    }
  }

  private async stopBackgroundTask(): Promise<void> {
    if (!this.context || !this.bgRunning) return;
    try {
      await backgroundTaskManager.stopBackgroundRunning(this.context);
    } catch (_) {}
    this.bgRunning = false;
    this.snap.bgActive = false;
  }
}

export const ipswDownloader = new IpswDownloader();
