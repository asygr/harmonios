import { TvPanel } from '../components/TvPanel';
import { TV_BACK } from '../model/TvControls';
import { tvOutput, TvSurface } from '../model/TvOutput';
import { common, Want } from '@kit.AbilityKit';
import { deviceInfo } from '@kit.BasicServicesKit';
import { webview } from '@kit.ArkWeb';
import { fileIo as fs } from '@kit.CoreFileKit';
import { hilog } from '@kit.PerformanceAnalysisKit';
import { display, window } from '@kit.ArkUI';
import { vibrator } from '@kit.SensorServiceKit';
import { loadRuntime, RuntimeExports } from 'libhm_load_probe.so';
import { cacheLibraryName } from 'ioscache';
import { HostLocationFix, simulatorHardwareBridge } from '../model/SimulatorHardwareBridge';
import { DuoViewportRect, fitDuoWindow, fitsBootPanel } from '../model/DuoViewport';
import {
  DUO_MODEL,
  DUO_POSTURE_EXPANDED,
  DUO_POSTURE_FOLDED,
  DuoCreaseRectPt,
  DuoHostBridge,
  DuoHostClass,
  classifyHostDisplay,
  defaultAngleForPosture,
  isFoldableDevice,
  postureFromAngle,
  queryCreaseRectsGuestPt,
  queryCurrentPosture,
  resolveDuoDisplayForPosture,
} from '../model/DuoHostBridge';
import { WatchShell } from '../components/WatchShell';
import { DuoShell } from '../components/DuoShell';
import { PhoneShell } from '../components/PhoneShell';
import { AssistiveTouchOverlay } from '../components/AssistiveTouchOverlay';

const DOMAIN = 0x484d;
const TAG = 'HarmoniosSimulator';

interface ActiveVmRuntimeConfig {
  iosRoot: string;
  iconsDir: string;
  cacheLibPath: string;
  systmModule: string;
}

interface FixedDisplayConfig {
  width: number;
  height: number;
  ppi: number;
  hz: number;
}

interface SimulatorLiveProcess {
  pid: number;
  ppid: number;
  executable: string;
}

interface SimulatorExitInfo {
  pid: number;
  executable: string;
  status: string;
  signal: number;
  syscall: number;
}

interface SimulatorBrightnessPayload {
  brightness: number;
  seq: number;
  landscape?: boolean;
  hingeRequest?: number;
}

interface SimWebViewSnapshot {
  id: number;
  x: number;
  y: number;
  w: number;
  h: number;
  visible: boolean;
  handlers?: string[];
  schemes?: string[];
  userScripts?: string[];
}

interface SimWebViewCommand {
  id: number;
  evalId: number;
  op: string;
  arg1: string;
  arg2: string;
}

interface SimWebViewPollPayload {
  views?: SimWebViewSnapshot[];
  commands?: SimWebViewCommand[];
}

class SimWebViewBridgeProxy {
  private readonly postFn: (name: string, bodyJson: string) => void;

  constructor(postFn: (name: string, bodyJson: string) => void) {
    this.postFn = postFn;
  }

  post(name: string, bodyJson: string): void {
    this.postFn(name, bodyJson);
  }
}

@Observed
class SimWebViewOverlay {
  id: number = 0;
  x: number = 0;
  y: number = 0;
  w: number = 1;
  h: number = 1;
  visible: boolean = false;
  attached: boolean = false;
  hasLoaded: boolean = false;
  handlers: string[] = [];
  userScripts: string[] = [];
  pendingCommands: SimWebViewCommand[] = [];
  controller: webview.WebviewController = new webview.WebviewController();

  constructor(id: number) {
    this.id = id;
  }
}

function buildSimWebKitShim(handlers: string[]): string {
  const namesJson = JSON.stringify(handlers);
  return `(function(){if(!window.webkit)window.webkit={};if(!window.webkit.messageHandlers)window.webkit.messageHandlers={};` +
    `var names=${namesJson};for(var i=0;i<names.length;i++){(function(n){` +
    `window.webkit.messageHandlers[n]={postMessage:function(b){try{var j=(b===undefined)?'null':JSON.stringify(b);` +
    `if(window.__hmBridge&&window.__hmBridge.post){window.__hmBridge.post(n,j);}}catch(e){}}};})(names[i]);}})();`;
}

function injectSimShimIntoHtml(html: string, handlers: string[], userScripts: string[] = []): string {
  let scripts = `<script>${buildSimWebKitShim(handlers)}</script>`;
  for (const s of userScripts) {
    if (s && s.length > 0) {
      scripts += `<script>${s}</script>`;
    }
  }
  const headIdx = html.search(/<head(\s[^>]*)?>/i);
  if (headIdx >= 0) {
    const closeIdx = html.indexOf('>', headIdx);
    if (closeIdx >= 0) {
      return html.slice(0, closeIdx + 1) + scripts + html.slice(closeIdx + 1);
    }
  }
  return scripts + html;
}

@Component
struct SimWebViewItem {
  @ObjectLink item: SimWebViewOverlay;
  @Prop viewportScale: number = 1;
  onPostEvent: (type: string, webViewId: number, evalId: number, arg1: string, arg2: string, arg3: string, flags: number) => void =
    () => {};
  onExecuteCommand: (item: SimWebViewOverlay, cmd: SimWebViewCommand) => void = () => {};

  private proxy: SimWebViewBridgeProxy = new SimWebViewBridgeProxy((name: string, bodyJson: string) => {
    this.onPostEvent('scriptMessage', this.item.id, 0, name, bodyJson, '', 0);
  });

  private injectShim(): void {
    if (!this.item.attached) return;
    try {
      this.item.controller.runJavaScript(buildSimWebKitShim(this.item.handlers)).catch(() => {});
      for (const s of this.item.userScripts) {
        if (s && s.length > 0) {
          this.item.controller.runJavaScript(s).catch(() => {});
        }
      }
    } catch (_) {}
  }

  private navFlags(): number {
    let flags = 0;
    try {
      if (this.item.controller.accessBackward()) flags |= 2;
      if (this.item.controller.accessForward()) flags |= 4;
    } catch (_) {}
    return flags;
  }

  build() {
    Web({ src: 'about:blank', controller: this.item.controller })
      .javaScriptAccess(true)
      .domStorageAccess(true)
      .fileAccess(true)
      .mixedMode(MixedMode.All)
      .cacheMode(CacheMode.Default)
      .backgroundColor('#FFFFFF')
      .position({ x: this.item.x * this.viewportScale, y: this.item.y * this.viewportScale })
      .width(Math.max(1, this.item.w * this.viewportScale))
      .height(Math.max(1, this.item.h * this.viewportScale))
      .visibility(this.item.visible ? Visibility.Visible : Visibility.None)
      .hitTestBehavior(this.item.visible ? HitTestMode.Default : HitTestMode.None)
      .onControllerAttached(() => {
        this.item.attached = true;
        try {
          this.item.controller.registerJavaScriptProxy(this.proxy, '__hmBridge', ['post']);
        } catch (_) {}
        const queued = this.item.pendingCommands.splice(0, this.item.pendingCommands.length);
        for (const cmd of queued) {
          this.onExecuteCommand(this.item, cmd);
        }
      })
      .onPageBegin((ev) => {
        const url = ev?.url ?? '';
        this.item.hasLoaded = true;
        this.injectShim();
        this.onPostEvent('navStart', this.item.id, 0, url, '', '', 1 | this.navFlags());
      })
      .onPageEnd((ev) => {
        const url = ev?.url ?? '';
        let title = '';
        try { title = this.item.controller.getTitle() ?? ''; } catch (_) {}
        this.injectShim();
        this.onPostEvent('navFinish', this.item.id, 0, url, title, '', this.navFlags());
      })
      .onTitleReceive((ev) => {
        const title = ev?.title ?? '';
        let url = '';
        try { url = this.item.controller.getUrl() ?? ''; } catch (_) {}
        this.onPostEvent('title', this.item.id, 0, url, title, '', this.navFlags());
      })
      .onErrorReceive((ev) => {
        const url = ev?.request?.getRequestUrl() ?? '';
        const info = ev?.error?.getErrorInfo() ?? 'load failed';
        this.onPostEvent('navFail', this.item.id, 0, url, '', info, this.navFlags());
      })
  }
}

interface SimulatorHwRuntimeExports extends RuntimeExports {
  setIosSimulatorMicPermission?: (granted: boolean) => boolean;
  setIosSimulatorCameraPermission?: (granted: boolean) => boolean;
  setIosSimulatorBluetoothState?: (cbState: number, poweredOn: boolean) => boolean;
  setIosSimulatorBattery?: (percent: number, charging: boolean, external: boolean) => boolean;
  setIosSimulatorCellular?: (inService: boolean, bars: number, dataNetworkType: number, carrierName: string) => boolean;
  setIosSimulatorWifiReport?: (
    powered: boolean,
    associated: boolean,
    rssi: number,
    frequency: number,
    linkSpeed: number,
    security: number,
    ssid: string,
    bssid: string
  ) => boolean;
  setIosSimulatorWifiScanLines?: (lines: string) => boolean;
  getIosSimulatorWifiScanRequestSeq?: () => number;
  addIosSimulatorBtLeAdv?: (
    addr: string,
    addrType: number,
    connectable: boolean,
    rssi: number,
    data: ArrayBuffer
  ) => boolean;
  addIosSimulatorBtClassicDevice?: (
    addr: string,
    cod: number,
    rssi: number,
    name: string
  ) => boolean;
  getIosSimulatorBtScanWantState?: () => number;
  setIosSimulatorLocation?: (
    lat: number, lon: number, alt: number, accuracy: number, speed: number, course: number,
    timestampMs: number, city: string, state: string, country: string, countryCode: string,
    subLocality: string, street: string, postalCode: string
  ) => boolean;
  getIosSimulatorBrightness?: () => SimulatorBrightnessPayload;
  dispatchIosSimulatorHinge?: (angleDeg: number, posture: number) => void;
  setIosSimulatorDuoShowBezel?: (show: boolean) => void;
  setIosSimulatorCreaseRegion?: (x: number, y: number, w: number, h: number) => void;
  setIosSimulatorDisplayGeometry?: (widthPx: number, heightPx: number, ppi: number, hz: number) => void;
  setIosSimulatorDeviceModel?: (model: string) => void;
}

interface SimulatorStatusPayload {
  running?: boolean;
  booting?: boolean;
  unpackingRoot?: boolean;
  unpackBytesDone?: number;
  unpackBytesTotal?: number;
  unpackEntries?: number;
  presentedFrames?: number;
  springBoardReady?: boolean;
  springBoardBootFlags?: number;
  frontSurfaceId?: number;
  frameWidth?: number;
  frameHeight?: number;
  totalSpawns?: number;
  totalExecHandoffs?: number;
  registeredTargets?: number;
  liveProcessCount?: number;
  bootError?: string;
  liveProcesses?: SimulatorLiveProcess[];
  recentExits?: SimulatorExitInfo[];
  displayBrightness?: number;
  displayBrightnessSeq?: number;
}

class SimulatorXComponentController extends XComponentController {
  private readonly onChanged: (surfaceId: string, rect: SurfaceRect) => void;

  constructor(onChanged: (surfaceId: string, rect: SurfaceRect) => void) {
    super();
    this.onChanged = onChanged;
  }

  onSurfaceChanged(surfaceId: string, rect: SurfaceRect): void {
    this.onChanged(surfaceId, rect);
  }
}

@Entry({ useSharedStorage: true })
@Component
struct SimulatorRunner {
  @LocalStorageProp('simulatorActive') @Watch('onSimulatorActiveChange') simulatorActive: boolean = true;
  @LocalStorageProp('simulatorWant') simulatorWant: Want | undefined = undefined;
  @LocalStorageProp('simulatorWantSeq') @Watch('onSimulatorWantChange') simulatorWantSeq: number = 0;

  @State firstFramePresented: boolean = false;
  @State bootPhaseText: string = '正在加载系统内核…';
  @State bootDetailText: string = '';
  @State bootErrorText: string = '';
  @State elapsedText: string = '0 ms';
  @State webViews: SimWebViewOverlay[] = [];
  @State private tvModel: string = '';
  @State private tvExternal: boolean = false;
  @State private tvAvailable: boolean = false;
  @State private tvError: string = '';
  @State isWatchMode: boolean = false;
  @State watchModelLabel: string = 'Apple Watch Series 9';
  @State assistiveTouchEnabled: boolean = true;
  @State hostViewportW: number = 400;
  @State hostViewportH: number = 840;
  @State isDuoMode: boolean = false;
  @State duoHostClass: DuoHostClass = 'adaptive-case';
  @State duoHingeAngle: number = 0;
  @State duoPosture: number = DUO_POSTURE_FOLDED;
  @State duoShowBezel: boolean = true;
  @State duoCreaseRectPt: DuoCreaseRectPt = { x: 0, y: 0, width: 0, height: 0 };
  @State duoContainerWidthVp: number = 428;
  @State duoContainerHeightVp: number = 926;

  private readonly duoBridge: DuoHostBridge = new DuoHostBridge();
  @State fitBootPanel: boolean = false;
  @State duoFrameLandscape: boolean = false;
  private duoDetentBucket: number = 3;
  private duoCommittedPosture: number = DUO_POSTURE_FOLDED;
  private duoAnimTimer: number = -1;
  private duoAnimStartMs: number = 0;
  private duoAnimDurationMs: number = 480;
  private duoAnimStartAngle: number = 0;
  private duoAnimTargetAngle: number = 0;
  private duoAnimTargetPosture: number | undefined = undefined;

  private runtime: RuntimeExports | undefined = undefined;
  private surfaceId: string = '';
  private surfaceWidthPx: number = 1284;
  private surfaceHeightPx: number = 2778;
  private surfaceWidthVp: number = 428;
  private surfaceHeightVp: number = 926;
  private pixelRatio: number = 3.0;
  private displayPpi: number = 458;
  private bootStartedMs: number = 0;
  private statusTimer: number = -1;
  private hwSyncTimer: number = -1;
  private lastWifiScanRequestSeq: number = 0;
  private lastBtScanWantBits: number = 0;
  private lastLandscape: boolean = false;
  private webViewPollTimer: number = -1;
  private simulatorStarted: boolean = false;
  private watchModel: string = '';
  private pendingOpenBundleId: string = '';
  private iosRootDir: string = '';
  private isFirstBoot: boolean = true;
  private bootCompleted: boolean = false;
  private bootWaitStartedMs: number = 0;
  private nextBootPromptAtMs: number = 0;
  @State private bootSlowDialogOpen: boolean = false;
  @State private bootSlowDialogMessage: string = '';
  private bootSlowDialogSnap: SimulatorStatusPayload | undefined = undefined;
  private bootSlowDialogElapsedMs: number = 0;
  private bootSlowDismissed: boolean = false;
  private lastBootPollMs: number = 0;
  private lastBootStage: string = 'launchd';
  private bootPromptCount: number = 0;
  private bootLogPath: string = '';
  private bootLogLines: number = 0;
  private loggedExitKeys: Set<string> = new Set<string>();
  private lastLoggedStage: string = '';
  private lastBootErrorLogged: string = '';
  private deadLaunchdSinceMs: number = 0;
  private deadLaunchdReported: boolean = false;

  private readonly xController: SimulatorXComponentController =
    new SimulatorXComponentController((sid: string, rect: SurfaceRect) => {
      this.handleSurfaceChanged(sid, rect);
    });

  aboutToAppear(): void {
    this.bootStartedMs = Date.now();
    this.readHostDisplayMetrics();
    this.duoContainerWidthVp = Math.max(1, this.surfaceWidthPx / Math.max(1, this.pixelRatio));
    this.duoContainerHeightVp = Math.max(1, this.surfaceHeightPx / Math.max(1, this.pixelRatio));
    this.detectGuestModeFromActiveVm();
    if (this.tvModel.length > 0 || this.isDuoMode) {
      const ctx = this.getUIContext().getHostContext() as common.UIAbilityContext;
      window.getLastWindow(ctx).then((win: window.Window) => {
        win.setPreferredOrientation(window.Orientation.AUTO_ROTATION_RESTRICTED).catch(() => {});
      }).catch(() => {});
    }
    if (this.tvModel === 'AppleTV14,1') {
      const ctx = this.getUIContext().getHostContext() as common.UIAbilityContext;
      tvOutput.start(ctx, (key: number) => this.tvPress(key), (surface: TvSurface): boolean => {
        if (!this.runtime) return false;
        return this.runtime.attachRenderSurface(surface.id, surface.width, surface.height, surface.density).success;
      }, () => this.restoreLocalSurface(), (available: boolean, active: boolean, error: string) => {
        this.tvAvailable = available;
        this.tvExternal = active;
        this.tvError = error;
      });
    }
    if (this.isDuoMode && !this.fitBootPanel) {
      this.startDuoHostBridge();
    }
    this.capturePendingOpenAppFromWant();
    this.startBootStatusPoller();
  }

  private detectGuestModeFromActiveVm(): void {
    try {
      const ctx = this.getUIContext().getHostContext() as common.UIAbilityContext | undefined;
      const filesDir = ctx?.getApplicationContext()?.filesDir ?? '/data/storage/el2/base/files';
      const activeVmPath = `${filesDir}/active_vm.json`;
      if (fs.accessSync(activeVmPath)) {
        const parsed = JSON.parse(fs.readTextSync(activeVmPath)) as Record<string, Object>;
        const osType = String(parsed['osType'] ?? '').trim().toLowerCase();
        const vmModel = String(parsed['deviceModel'] ?? parsed['model'] ?? '').trim();
        if (osType === 'tvos' || vmModel === 'AppleTV14,1') {
          this.tvModel = 'AppleTV14,1';
        } else if (osType === 'homeview' || vmModel === 'HomeAccessory17,1') {
          this.tvModel = 'HomeAccessory17,1';
        } else if (osType === 'watch') {
          this.isWatchMode = true;
        }
        if (vmModel === DUO_MODEL) {
          this.enableDuoMode(filesDir);
        }
      }
      const vmCfg = this.resolveActiveVmConfig(filesDir);
      this.loadAssistiveTouchSetting(vmCfg.iosRoot);
      this.detectGuestModeFromRoot(vmCfg.iosRoot, filesDir);
    } catch (_) {}
  }

  private duoPostureFilePath(filesDir: string): string {
    return `${filesDir}/duo_posture.json`;
  }

  private loadSavedDuoPosture(filesDir: string): number | undefined {
    try {
      const p = this.duoPostureFilePath(filesDir);
      if (!fs.accessSync(p)) {
        return undefined;
      }
      const parsed = JSON.parse(fs.readTextSync(p)) as Record<string, Object>;
      const raw = Number(parsed['posture']);
      if (raw === DUO_POSTURE_FOLDED || raw === DUO_POSTURE_EXPANDED) {
        hilog.info(DOMAIN, TAG, 'Loaded saved Duo posture=%{public}d from %{public}s', raw, p);
        return raw;
      }
    } catch (err) {
      hilog.warn(DOMAIN, TAG, 'loadSavedDuoPosture failed: %{public}s', String(err));
    }
    return undefined;
  }

  private saveDuoPosture(posture: number): void {
    try {
      const ctx = this.getUIContext().getHostContext() as common.UIAbilityContext | undefined;
      const filesDir = ctx?.getApplicationContext()?.filesDir ?? '/data/storage/el2/base/files';
      const normalized = posture === DUO_POSTURE_FOLDED ? DUO_POSTURE_FOLDED : DUO_POSTURE_EXPANDED;
      const p = this.duoPostureFilePath(filesDir);
      const f = fs.openSync(p, fs.OpenMode.CREATE | fs.OpenMode.WRITE_ONLY | fs.OpenMode.TRUNC);
      try {
        fs.writeSync(f.fd, JSON.stringify({ posture: normalized }));
      } finally {
        fs.closeSync(f);
      }
    } catch (_) {}
  }

  private enableDuoMode(_explicitFilesDir?: string): void {
    if (this.isDuoMode) {
      return;
    }
    this.fitBootPanel = fitsBootPanel(deviceInfo.productModel, isFoldableDevice());
    this.isDuoMode = true;
    this.duoHostClass = this.fitBootPanel ? 'native-wide-fold' :
      classifyHostDisplay(this.surfaceWidthPx, this.surfaceHeightPx);
    // Always boot iPhone Duo in the folded (closed, 0°) posture.
    const posture = DUO_POSTURE_FOLDED;
    hilog.info(DOMAIN, TAG,
      'enableDuoMode: fitBootPanel=%{public}s foldable=%{public}s posture=%{public}d (always folded on boot)',
      String(this.fitBootPanel), String(isFoldableDevice()), posture);
    const panel = resolveDuoDisplayForPosture(posture);
    this.duoFrameLandscape = panel.width > panel.height;
    this.duoPosture = posture;
    this.duoCommittedPosture = posture;
    this.duoHingeAngle = defaultAngleForPosture(posture);
    this.duoDetentBucket = this.duoDetentBucketForAngle(this.duoHingeAngle);
    this.syncDuoCreaseFromHost();
  }

  private duoWindowViewport(): DuoViewportRect {
    const panel = resolveDuoDisplayForPosture(this.duoPosture);
    return fitDuoWindow(this.duoContainerWidthVp, this.duoContainerHeightVp,
      panel.width, panel.height, this.duoFrameLandscape);
  }

  private duoDetentBucketForAngle(angleDeg: number): number {
    if (angleDeg < 30) {
      return 0;
    }
    if (angleDeg < 90) {
      return 1;
    }
    if (angleDeg < 150) {
      return 2;
    }
    return 3;
  }

  private startDuoHostBridge(): void {
    this.duoBridge.start({
      onFoldAngleChange: (angleDeg: number, posture: number) => {
        this.applyDuoHingeAngle(angleDeg, posture, false);
      },
      onFoldStatusChange: (posture: number) => {
        const angle = defaultAngleForPosture(posture);
        this.applyDuoHingeAngle(angle, posture, false);
        this.syncDuoCreaseFromHost();
      },
      onDisplayModeChange: (_mode: number) => {
        this.readHostDisplayMetrics();
        this.duoHostClass = classifyHostDisplay(this.surfaceWidthPx, this.surfaceHeightPx);
        this.syncDuoCreaseFromHost();
      },
    });
  }

  private syncDuoCreaseFromHost(): void {
    const disp = resolveDuoDisplayForPosture(this.duoPosture);
    const guestW = disp.width / 3;
    const guestH = disp.height / 3;
    const rects = queryCreaseRectsGuestPt(
      this.surfaceWidthPx,
      this.surfaceHeightPx,
      guestW,
      guestH,
      this.getUIContext()
    );
    if (rects.length > 0) {
      this.duoCreaseRectPt = rects[0];
    } else if (this.duoPosture === DUO_POSTURE_FOLDED) {
      this.duoCreaseRectPt = { x: 0, y: 0, width: 0, height: 0 };
    } else {
      // Synthetic narrow center crease in guest pt for adaptive-case simulation
      const creaseWidthPt = 4;
      this.duoCreaseRectPt = {
        x: Math.max(0, (guestW - creaseWidthPt) / 2),
        y: 0,
        width: creaseWidthPt,
        height: guestH,
      };
    }
    const rt = this.runtime as SimulatorHwRuntimeExports | undefined;
    try {
      rt?.setIosSimulatorCreaseRegion?.(
        this.duoCreaseRectPt.x,
        this.duoCreaseRectPt.y,
        this.duoCreaseRectPt.width,
        this.duoCreaseRectPt.height
      );
    } catch (_) {}
  }

  private pushDuoStateToNative(postureChanged: boolean): void {
    const rt = this.runtime as SimulatorHwRuntimeExports | undefined;
    if (!rt) {
      return;
    }
    if (postureChanged) {
      const disp = resolveDuoDisplayForPosture(this.duoPosture);
      hilog.info(DOMAIN, TAG,
        'pushDuoStateToNative: posture=%{public}d angle=%{public}d disp=%{public}dx%{public}d',
        this.duoPosture, Math.round(this.duoHingeAngle), disp.width, disp.height);
      try {
        rt.setIosSimulatorDisplayGeometry?.(disp.width, disp.height, disp.ppi, disp.hz);
      } catch (_) {}
    }
    try {
      rt.dispatchIosSimulatorHinge?.(this.duoHingeAngle, this.duoPosture);
      rt.setIosSimulatorDuoShowBezel?.(this.duoShowBezel);
    } catch (_) {}
    this.syncDuoCreaseFromHost();
  }

  private stopDuoAnimation(): void {
    if (this.duoAnimTimer !== -1) {
      clearInterval(this.duoAnimTimer);
      this.duoAnimTimer = -1;
    }
  }

  private animateDuoHingeTo(targetAngle: number, targetPosture?: number): void {
    const clampedTarget = Math.max(0, Math.min(180, targetAngle));
    const startAngle = this.duoHingeAngle;
    this.stopDuoAnimation();
    if (Math.abs(clampedTarget - startAngle) < 0.5) {
      this.applyDuoHingeAngle(clampedTarget, targetPosture, true, true);
      return;
    }
    this.duoAnimStartAngle = startAngle;
    this.duoAnimTargetAngle = clampedTarget;
    this.duoAnimTargetPosture = targetPosture;
    this.duoAnimStartMs = Date.now();
    // Match Xcode DeviceHub critically-damped spring kinematics:
    // ~250ms swing through 90° and ~780ms silky ease-out settle for a full 180° fold/unfold.
    const delta = Math.abs(clampedTarget - startAngle);
    this.duoAnimDurationMs = Math.max(420, Math.min(820, Math.round(360 + (delta / 180) * 460)));

    this.duoAnimTimer = setInterval(() => {
      const elapsed = Date.now() - this.duoAnimStartMs;
      const p = Math.max(0, Math.min(1, elapsed / this.duoAnimDurationMs));
      // Critically-damped spring: 1 - (1 + omega * t) * exp(-omega * t), normalized to [0, 1]
      const omega = 6.8;
      const raw = 1 - (1 + omega * p) * Math.exp(-omega * p);
      const norm = 1 - (1 + omega) * Math.exp(-omega);
      const eased = Math.max(0, Math.min(1, raw / norm));
      const curAngle = this.duoAnimStartAngle + (this.duoAnimTargetAngle - this.duoAnimStartAngle) * eased;
      const done = p >= 1;
      const nextAngle = done ? this.duoAnimTargetAngle : curAngle;
      // Commit native display geometry right when settled so display switch never causes mid-flight snaps.
      this.applyDuoHingeAngle(nextAngle, done ? this.duoAnimTargetPosture : undefined, done, done);
      if (done) {
        this.stopDuoAnimation();
      }
    }, 8);
  }

  private applyDuoHingeAngle(
    angleDeg: number,
    explicitPosture?: number,
    withHaptic: boolean = true,
    commitNativeGeometry: boolean = true
  ): void {
    const clamped = Math.max(0, Math.min(180, angleDeg));
    const nextPosture = explicitPosture !== undefined ? explicitPosture : postureFromAngle(clamped);
    const prevPosture = this.duoPosture;
    const prevDisplay = resolveDuoDisplayForPosture(prevPosture);
    const nextDisplay = resolveDuoDisplayForPosture(nextPosture);
    const displayChanged = prevDisplay.width !== nextDisplay.width || prevDisplay.height !== nextDisplay.height;

    if (withHaptic) {
      const nextBucket = this.duoDetentBucketForAngle(clamped);
      if (nextBucket !== this.duoDetentBucket) {
        this.duoDetentBucket = nextBucket;
        this.triggerHaptic(false);
      }
    }

    this.duoHingeAngle = clamped;
    this.duoPosture = nextPosture;
    const rt = this.runtime as SimulatorHwRuntimeExports | undefined;
    if (rt) {
      // Always push the live hinge angle (lock-free atomic in Rust) so the GPU 3D
      // perspective fold shader tracks every frame of the animation smoothly.
      try {
        rt.dispatchIosSimulatorHinge?.(this.duoHingeAngle, this.duoPosture);
      } catch (_) {}
    }
    if (commitNativeGeometry) {
      const committedDisplay = resolveDuoDisplayForPosture(this.duoCommittedPosture);
      const committedChanged =
        committedDisplay.width !== nextDisplay.width ||
        committedDisplay.height !== nextDisplay.height ||
        this.duoCommittedPosture !== nextPosture;
      this.duoCommittedPosture = nextPosture;
      if (!this.fitBootPanel && !isFoldableDevice() && committedChanged) {
        this.saveDuoPosture(nextPosture);
      }
      this.pushDuoStateToNative(committedChanged);
    }
  }

  private resolveWatchDisplayConfig(): FixedDisplayConfig {
    if (this.watchModel === 'Watch7,5') {
      return { width: 410, height: 502, ppi: 338, hz: 60 };
    }
    if (this.watchModel === 'Watch7,2' || this.watchModel === 'Watch7,4') {
      return { width: 396, height: 484, ppi: 326, hz: 60 };
    }
    if (this.watchModel === 'Watch7,1' || this.watchModel === 'Watch7,3') {
      return { width: 352, height: 430, ppi: 326, hz: 60 };
    }
    return { width: 396, height: 484, ppi: 326, hz: 60 };
  }

  private capturePendingOpenAppFromWant(): void {
    const params = this.simulatorWant?.parameters;
    if (!params) {
      return;
    }
    const raw = params['targetBundleId'] ?? params['bundleId'];
    const bid = raw !== undefined ? String(raw).trim() : '';
    if (bid.length > 0) {
      this.pendingOpenBundleId = bid;
      this.flushPendingOpenApp();
    }
  }

  private onSimulatorWantChange(): void {
    this.capturePendingOpenAppFromWant();
  }

  private flushPendingOpenApp(): void {
    if (this.pendingOpenBundleId.length === 0 || !this.bootCompleted || !this.runtime) {
      return;
    }
    const bid = this.pendingOpenBundleId;
    this.pendingOpenBundleId = '';
    try {
      this.runtime.openIosSimulatorApp?.(bid);
      hilog.info(DOMAIN, TAG, 'Opened target app inside SimulatorRunner bundleId=%{public}s', bid);
    } catch (err) {
      hilog.warn(DOMAIN, TAG, 'openIosSimulatorApp failed for %{public}s: %{public}s', bid, String(err));
    }
  }

  aboutToDisappear(): void {
    if (this.tvModel === 'AppleTV14,1') tvOutput.dispose();
    this.stopBootStatusPoller();
    this.stopHardwareSyncPoller();
    this.stopWebViewBridgePoller();
    this.stopDuoAnimation();
    this.duoBridge.stop();
    simulatorHardwareBridge.stopBluetoothObserver();
    simulatorHardwareBridge.stopWifiObserver();
    simulatorHardwareBridge.stopStatusTelemetryObserver();
    simulatorHardwareBridge.stopLocationObserver();
    try {
      this.runtime?.detachRenderSurface();
    } catch (_) {}
  }

  private tvPress(code: number): void {
    if (code && this.firstFramePresented) this.dispatchAssistiveButton(code >>> 16, code & 0xffff, 45);
  }

  onBackPress(): boolean {
    if (this.tvModel === 'AppleTV14,1' && this.firstFramePresented) {
      this.tvPress(TV_BACK);
      return true;
    }
    const rt = this.runtime;
    if (rt && rt.dispatchIosSimulatorButton && this.firstFramePresented) {
      // Deliver real Apple IOHID Home/Menu button press+release (0x0C / 0x40)
      // to backboardd -> SpringBoard instead of exiting Simulator Mode abruptly.
      rt.dispatchIosSimulatorButton(0x0C, 0x40, true);
      setTimeout(() => {
        this.runtime?.dispatchIosSimulatorButton?.(0x0C, 0x40, false);
      }, 45);
      return true;
    }
    return false;
  }

  private openAppInStandaloneWindow(pid: number, bundleId: string): void {
    if (pid <= 0) return;
    const ctx = this.getUIContext().getHostContext() as common.UIAbilityContext | undefined;
    if (!ctx) return;
    ctx.startAbility({
      bundleName: ctx.abilityInfo.bundleName,
      abilityName: 'HarmoniosSpecifiedAbility',
      parameters: {
        simulatorProjectedPid: pid,
        bundleId: bundleId
      }
    }).catch((err: Error) => {
      hilog.error(DOMAIN, TAG, 'openAppInStandaloneWindow failed pid=%{public}d: %{public}s',
        pid, err?.message ?? String(err));
    });
  }

  private onSimulatorActiveChange(): void {
    if (this.tvModel === 'AppleTV14,1') tvOutput.setActive(this.simulatorActive);
    if (!this.tvExternal && this.simulatorActive) this.restoreLocalSurface();
  }

  private restoreLocalSurface(): void {
    if (this.surfaceId.length > 0 && this.runtime) {
      this.runtime.setActiveProjectedWindow?.(0);
      this.runtime.attachRenderSurface(
        this.surfaceId,
        this.surfaceWidthPx,
        this.surfaceHeightPx,
        this.pixelRatio
      );
    }
  }

  private readHostDisplayMetrics(): void {
    try {
      const d = display.getDefaultDisplaySync();
      if (d.width > 0 && d.height > 0) {
        this.surfaceWidthPx = Math.round(d.width);
        this.surfaceHeightPx = Math.round(d.height);
      }
      if (d.densityPixels > 0) {
        this.pixelRatio = d.densityPixels;
      }
      if (d.densityDPI > 0) {
        this.displayPpi = Math.round(d.densityDPI);
      }
    } catch (_) {}
  }

  private resolveActiveVmConfig(filesDir: string): ActiveVmRuntimeConfig {
    let cacheModule = 'ioscache';
    let systmModule = 'iossystm';
    let iosRoot = '';
    try {
      const activeVmPath = `${filesDir}/active_vm.json`;
      if (fs.accessSync(activeVmPath)) {
        const raw = fs.readTextSync(activeVmPath);
        const parsed = JSON.parse(raw) as Record<string, Object>;
        const rootRel = String(parsed['rootDir'] ?? '').trim();
        const parsedCache = String(parsed['cacheModule'] ?? '').trim();
        const parsedSystm = String(parsed['systmModule'] ?? '').trim();
        if (parsedCache.length === 8) {
          cacheModule = parsedCache;
        }
        if (parsedSystm.length === 8) {
          systmModule = parsedSystm;
        }
        if (rootRel.length > 0 && rootRel !== 'ios-root') {
          iosRoot = rootRel.startsWith('/') ? rootRel : `${filesDir}/${rootRel}`;
        }
      }
    } catch (_) {}

    if (iosRoot.length === 0) {
      const candidates: string[] = [
        `${filesDir}/ios-root`,
        '/data/storage/el2/base/files/ios-root',
      ];
      for (const dir of candidates) {
        try {
          if (fs.accessSync(`${dir}/sbin/launchd`)) {
            iosRoot = dir;
            break;
          }
        } catch (_) {}
      }
      if (iosRoot.length === 0) {
        iosRoot = `${filesDir}/ios-root`;
      }
    }

    const iconsDir = cacheModule !== 'ioscache'
      ? `${filesDir}/guest-icons-${cacheModule}`
      : `${filesDir}/guest-icons`;
    const cacheLibPath = cacheModule.startsWith('hmc_') && cacheModule.length === 8
      ? `libhm_ioscache_${cacheModule.substring(4)}.so`
      : cacheLibraryName;
    return {
      iosRoot: iosRoot,
      iconsDir: iconsDir,
      cacheLibPath: cacheLibPath,
      systmModule: systmModule,
    };
  }

  private resolveIosRootDir(filesDir: string): string {
    return this.resolveActiveVmConfig(filesDir).iosRoot;
  }

  private detectGuestModeFromRoot(iosRoot: string, filesDir?: string): void {
    try {
      const identity = fs.readTextSync(`${iosRoot}/System/Library/Caches/harmonios/identity`);
      const model = identity.split('\n').find((line: string) => line.startsWith('machine='))?.slice(8).trim();
      if (model === 'AppleTV14,1' || model === 'HomeAccessory17,1') {
        this.tvModel = model;
      }
    } catch (_) {}
    if (this.tvModel.length > 0) return;
    try {
      const featPath = `${iosRoot}/System/Library/Caches/harmonios/features.json`;
      if (fs.accessSync(featPath)) {
        const parsed = JSON.parse(fs.readTextSync(featPath)) as Record<string, Object>;
        const model = String(parsed['deviceModel'] ?? '');
        if (model === DUO_MODEL) {
          this.enableDuoMode(filesDir);
          return;
        }
        if (model.startsWith('Watch')) {
          this.isWatchMode = true;
          this.watchModel = model;
          this.watchModelLabel = this.formatWatchModelLabel(model);
          return;
        }
      }
    } catch (_) {}
    if (this.isWatchMode && this.watchModel.length > 0) {
      return;
    }
    try {
      const svPath = `${iosRoot}/System/Library/CoreServices/SystemVersion.plist`;
      if (fs.accessSync(svPath)) {
        const content = fs.readTextSync(svPath);
        if (content.indexOf('Watch OS') >= 0) {
          this.isWatchMode = true;
          if (this.watchModel.length === 0) {
            this.watchModel = 'Watch7,1';
            this.watchModelLabel = this.formatWatchModelLabel(this.watchModel);
          }
        }
      }
    } catch (_) {}
  }

  private formatWatchModelLabel(model: string): string {
    if (model === 'Watch7,5') {
      return 'Apple Watch Ultra 2';
    }
    if (model === 'Watch7,2' || model === 'Watch7,4') {
      return 'Apple Watch Series 9 · 45mm';
    }
    if (model === 'Watch7,1' || model === 'Watch7,3') {
      return 'Apple Watch Series 9 · 41mm';
    }
    return 'Apple Watch';
  }

  private triggerHaptic(strong: boolean): void {
    try {
      vibrator.startVibration(
        {
          type: 'time',
          duration: strong ? 14 : 6,
        },
        {
          id: 0,
          usage: 'touch',
        }
      ).catch(() => {});
    } catch (_) {}
  }

  private dispatchButtonState(usagePage: number, usage: number, down: boolean): void {
    try {
      this.runtime?.dispatchIosSimulatorButton?.(usagePage, usage, down);
    } catch (_) {}
  }

  private dispatchScroll(dx: number, dy: number): void {
    try {
      this.runtime?.dispatchIosSimulatorScroll?.(dx, dy);
    } catch (_) {}
  }

  private dispatchAssistiveSwipe(
    x0: number,
    y0: number,
    x1: number,
    y1: number,
    durationMs: number,
    holdEndMs: number = 0
  ): void {
    const rt = this.runtime;
    if (!rt?.dispatchIosSimulatorTouch) {
      return;
    }
    const steps = Math.max(6, Math.round(durationMs / 16));
    const stepMs = Math.max(8, Math.round(durationMs / steps));
    rt.dispatchIosSimulatorTouch(0, 0, x0, y0);
    for (let i = 1; i <= steps; i++) {
      const t = i / steps;
      const cx = x0 + (x1 - x0) * t;
      const cy = y0 + (y1 - y0) * t;
      setTimeout(() => {
        this.runtime?.dispatchIosSimulatorTouch?.(0, 1, cx, cy);
      }, i * stepMs);
    }
    setTimeout(() => {
      this.runtime?.dispatchIosSimulatorTouch?.(0, 2, x1, y1);
    }, steps * stepMs + holdEndMs + 12);
  }

  private dispatchAssistiveButton(usagePage: number, usage: number, holdMs: number = 60): void {
    const rt = this.runtime;
    if (!rt?.dispatchIosSimulatorButton) {
      return;
    }
    rt.dispatchIosSimulatorButton(usagePage, usage, true);
    setTimeout(() => {
      this.runtime?.dispatchIosSimulatorButton?.(usagePage, usage, false);
    }, holdMs);
  }

  private openInstallerFromAssistive(): void {
    const ctx = this.getUIContext().getHostContext() as common.UIAbilityContext | undefined;
    if (!ctx) {
      return;
    }
    ctx.startAbility({
      bundleName: 'fun.oboard.harmonios.installer',
      abilityName: 'InstallerAbility',
    }).catch((err: Error) => {
      hilog.error(DOMAIN, TAG, 'openInstallerFromAssistive failed: %{public}s', err?.message ?? String(err));
    });
  }

  private loadAssistiveTouchSetting(iosRoot: string): void {
    try {
      const featPath = `${iosRoot}/System/Library/Caches/harmonios/features.json`;
      if (!fs.accessSync(featPath)) {
        this.assistiveTouchEnabled = true;
        return;
      }
      const raw = fs.readTextSync(featPath);
      const parsed = JSON.parse(raw) as Record<string, Object>;
      if (typeof parsed['assistiveTouchEnabled'] === 'boolean') {
        this.assistiveTouchEnabled = parsed['assistiveTouchEnabled'] as boolean;
      } else {
        this.assistiveTouchEnabled = true;
      }
    } catch (_) {
      this.assistiveTouchEnabled = true;
    }
  }

  private ensureSimulatorBooted(): void {
    const ctx = this.getUIContext().getHostContext() as common.UIAbilityContext | undefined;
    const filesDir = ctx?.getApplicationContext()?.filesDir ?? '/data/storage/el2/base/files';
    const vmCfg = this.resolveActiveVmConfig(filesDir);
    this.loadAssistiveTouchSetting(vmCfg.iosRoot);

    if (!this.runtime) {
      try {
        hilog.info(DOMAIN, TAG, 'Loading VM runtime cache=%{public}s systm=%{public}s root=%{public}s',
          vmCfg.cacheLibPath, vmCfg.systmModule, vmCfg.iosRoot);
        this.runtime = loadRuntime(vmCfg.cacheLibPath, vmCfg.systmModule);
      } catch (err) {
        this.bootErrorText = `加载运行时失败：${String(err)}`;
        hilog.error(DOMAIN, TAG, '%{public}s', this.bootErrorText);
        return;
      }
    }

    if (!this.tvExternal && this.surfaceId.length > 0) {
      this.runtime.setActiveProjectedWindow?.(0);
      const attachRes = this.runtime.attachRenderSurface(
        this.surfaceId,
        this.surfaceWidthPx,
        this.surfaceHeightPx,
        this.pixelRatio
      );
      hilog.info(DOMAIN, TAG, 'Attached simulator XComponent surface=%{public}s %{public}dx%{public}d ok=%{public}s',
        this.surfaceId, this.surfaceWidthPx, this.surfaceHeightPx, String(attachRes.success));
    }

    if (this.simulatorStarted) {
      return;
    }

    const startFn = this.runtime.startIosSimulator;
    if (!startFn) {
      this.bootErrorText = '当前 hmruntime 未导出 startIosSimulator 接口';
      return;
    }

    const iosRoot = vmCfg.iosRoot;
    this.iosRootDir = iosRoot;
    this.isFirstBoot = !this.hasCompletedBootMarker(iosRoot);
    this.detectGuestModeFromRoot(iosRoot, filesDir);
    this.initBootLog(filesDir, iosRoot);
    try {
      this.runtime.startIosAppBridgeServer?.(iosRoot, vmCfg.iconsDir);
    } catch (_) {}
    this.ensureCameraProviderInstalled(ctx, iosRoot);
    let fixedDisplay: FixedDisplayConfig | undefined = this.isWatchMode ? this.resolveWatchDisplayConfig() : undefined;
    if (this.tvModel === 'AppleTV14,1') {
      fixedDisplay = { width: 3840, height: 2160, ppi: 160, hz: tvOutput.refresh };
    } else if (this.tvModel === 'HomeAccessory17,1') {
      fixedDisplay = { width: 1088, height: 1088, ppi: 220, hz: 60 };
    }
    const duoDisplay = this.isDuoMode ? resolveDuoDisplayForPosture(this.duoPosture) : undefined;
    const simWidthPx = fixedDisplay ? fixedDisplay.width : (duoDisplay ? duoDisplay.width : this.surfaceWidthPx);
    const simHeightPx = fixedDisplay ? fixedDisplay.height : (duoDisplay ? duoDisplay.height : this.surfaceHeightPx);
    const simPpi = fixedDisplay ? fixedDisplay.ppi : (duoDisplay ? duoDisplay.ppi : this.displayPpi);
    const simHz = fixedDisplay ? fixedDisplay.hz : (duoDisplay ? duoDisplay.hz : 120);
    if (this.isDuoMode) {
      this.duoCommittedPosture = this.duoPosture;
      try {
        (this.runtime as SimulatorHwRuntimeExports).setIosSimulatorDeviceModel?.(DUO_MODEL);
      } catch (_) {}
    }
    const res = startFn(
      iosRoot,
      filesDir,
      simWidthPx,
      simHeightPx,
      simPpi,
      simHz
    );
    if (!res.success) {
      this.bootErrorText = this.describeBootError(res.error, iosRoot);
      this.appendBootLog(`START_FAIL error=${res.error}`);
      hilog.error(DOMAIN, TAG, 'startIosSimulator failed: %{public}s', res.error);
      return;
    }
    this.simulatorStarted = true;
    this.bootErrorText = '';
    this.appendBootLog('START_OK');
    if (this.isDuoMode) {
      this.pushDuoStateToNative(false);
    }
    this.initHardwareBridges(ctx);
    this.flushPendingOpenApp();
  }

  private ensureCameraProviderInstalled(ctx: common.UIAbilityContext | undefined, iosRoot: string): void {
    if (!ctx || !iosRoot) {
      return;
    }
    try {
      const dir = `${iosRoot}/System/Library/MediaCapture`;
      const dst = `${dir}/ISP.mediacapture`;
      const bytes = ctx.resourceManager.getRawFileContentSync('ISP.mediacapture');
      if (!bytes || bytes.byteLength === 0) {
        return;
      }
      if (!fs.accessSync(dir)) {
        fs.mkdirSync(dir, true);
      }
      let needWrite = true;
      try {
        const st = fs.statSync(dst);
        if (st.size === bytes.byteLength) {
          needWrite = false;
        }
      } catch (_) {}
      if (needWrite) {
        const f = fs.openSync(dst, fs.OpenMode.CREATE | fs.OpenMode.WRITE_ONLY | fs.OpenMode.TRUNC);
        try {
          fs.writeSync(f.fd, bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength));
        } finally {
          fs.closeSync(f);
        }
        hilog.info(DOMAIN, TAG, 'Installed ISP.mediacapture (%{public}d bytes) -> %{public}s', bytes.byteLength, dst);
      }
    } catch (err) {
      hilog.warn(DOMAIN, TAG, 'ensureCameraProviderInstalled failed: %{public}s', String(err));
    }
  }

  private initHardwareBridges(ctx: common.UIAbilityContext | undefined): void {
    this.startHardwareSyncPoller();
    // Motion/orientation sensors now run natively inside C++ (libohsensor.so /
    // vpm_hardware_bridge.cpp) directly calling Rust HID queues with zero ArkTS/N-API overhead.
    // HTTP/HTTPS traffic now runs directly in the Rust Tokio+reqwest+rustls stack
    // inside hmruntime (zero ArkTS/N-API polling, HTTP/2 multiplexing + DNS cache).
    this.startWebViewBridgePoller();
    if (!ctx) {
      return;
    }
    simulatorHardwareBridge.requestHardwarePermissions(ctx).then((state) => {
      this.syncHostHardwareState(state.microphoneGranted, state.cameraGranted, state.bluetoothCbState, state.bluetoothPoweredOn);
      simulatorHardwareBridge.startBluetoothObserver((cbState: number, poweredOn: boolean) => {
        this.syncHostHardwareState(state.microphoneGranted, state.cameraGranted, cbState, poweredOn);
      });
      simulatorHardwareBridge.setBluetoothScanCallbacks(
        (deviceId, addrType, connectable, rssi, data) => {
          const rt = this.runtime as SimulatorHwRuntimeExports | undefined;
          try {
            rt?.addIosSimulatorBtLeAdv?.(deviceId, addrType, connectable, rssi, data);
          } catch (_) {}
        },
        (deviceId, cod, rssi, name) => {
          const rt = this.runtime as SimulatorHwRuntimeExports | undefined;
          try {
            rt?.addIosSimulatorBtClassicDevice?.(deviceId, cod, rssi, name);
          } catch (_) {}
        }
      );
      simulatorHardwareBridge.startWifiObserver(
        (report) => {
          const rt = this.runtime as SimulatorHwRuntimeExports | undefined;
          try {
            rt?.setIosSimulatorWifiReport?.(
              report.powered, report.associated, report.rssi, report.frequency,
              report.linkSpeed, report.security, report.ssid, report.bssid
            );
          } catch (_) {}
        },
        (lines: string) => {
          const rt = this.runtime as SimulatorHwRuntimeExports | undefined;
          try {
            rt?.setIosSimulatorWifiScanLines?.(lines);
          } catch (_) {}
        }
      );
      simulatorHardwareBridge.startStatusTelemetryObserver(
        (bat) => {
          const rt = this.runtime as SimulatorHwRuntimeExports | undefined;
          try {
            // On Apple Watch, reporting external charging while plugged into USB
            // triggers watchOS Nightstand Mode; keep battery % live without forcing Nightstand.
            const chg = this.isWatchMode ? false : bat.charging;
            const ext = this.isWatchMode ? false : bat.external;
            rt?.setIosSimulatorBattery?.(bat.percent, chg, ext);
          } catch (_) {}
        },
        (cell) => {
          const rt = this.runtime as SimulatorHwRuntimeExports | undefined;
          try {
            rt?.setIosSimulatorCellular?.(cell.inService, cell.bars, cell.dataNetworkType, cell.carrierName);
          } catch (_) {}
        }
      );
      simulatorHardwareBridge.startLocationObserver((fix: HostLocationFix) => {
        const rt = this.runtime as SimulatorHwRuntimeExports | undefined;
        try {
          rt?.setIosSimulatorLocation?.(
            fix.latitude, fix.longitude, fix.altitude, fix.accuracy,
            fix.speed, fix.direction, fix.timestampMs,
            fix.city, fix.state, fix.country, fix.countryCode,
            fix.subLocality, fix.street, fix.postalCode
          );
        } catch (_) {}
      });
    }).catch(() => {});
  }

  private syncHostHardwareState(micGranted: boolean, cameraGranted: boolean, btCbState: number, btPoweredOn: boolean): void {
    const rt = this.runtime as SimulatorHwRuntimeExports | undefined;
    if (!rt) {
      return;
    }
    try {
      rt.setIosSimulatorMicPermission?.(micGranted);
    } catch (_) {}
    try {
      rt.setIosSimulatorCameraPermission?.(cameraGranted);
    } catch (_) {}
    try {
      rt.setIosSimulatorBluetoothState?.(btCbState, btPoweredOn);
    } catch (_) {}
  }

  private startHardwareSyncPoller(): void {
    if (this.hwSyncTimer !== -1) {
      return;
    }
    this.hwSyncTimer = setInterval(() => {
      const rt = this.runtime as SimulatorHwRuntimeExports | undefined;
      if (!rt) {
        return;
      }
      try {
        if (rt.getIosSimulatorBrightness) {
          // Lock-free NAPI getter: zero Sim().mutex contention, zero JSON
          // serialization/parsing on the ArkTS UI/touch main thread.
          const br = rt.getIosSimulatorBrightness();
          if (br && br.seq > 0) {
            simulatorHardwareBridge.applyGuestBrightness(br.brightness, br.seq);
          }
          if (this.isDuoMode && br?.hingeRequest !== undefined) {
            this.animateDuoHingeTo(br.hingeRequest, postureFromAngle(br.hingeRequest));
          }
          const guestLandscape = Boolean(br && br.landscape);
          if (br?.landscape !== undefined && this.firstFramePresented &&
            this.duoFrameLandscape !== guestLandscape) {
            this.duoFrameLandscape = guestLandscape;
          }
          if (!this.tvModel && !this.isDuoMode && guestLandscape !== this.lastLandscape) {
            this.lastLandscape = guestLandscape;
            const ctx = this.getUIContext().getHostContext() as common.UIAbilityContext | undefined;
            if (ctx) {
              const target = guestLandscape
                ? window.Orientation.LANDSCAPE
                : window.Orientation.PORTRAIT;
              window.getLastWindow(ctx).then((win) => {
                hilog.info(DOMAIN, TAG,
                  'setPreferredOrientation -> %{public}d (guestLandscape=%{public}s)',
                  target, String(guestLandscape));
                win.setPreferredOrientation(target).catch((err: Error) => {
                  hilog.warn(DOMAIN, TAG, 'setPreferredOrientation failed: %{public}s', String(err));
                });
              }).catch((err: Error) => {
                hilog.warn(DOMAIN, TAG, 'getLastWindow failed: %{public}s', String(err));
              });
            }
          }
          const wifiReqSeq = rt.getIosSimulatorWifiScanRequestSeq?.() ?? 0;
          if (wifiReqSeq > this.lastWifiScanRequestSeq) {
            this.lastWifiScanRequestSeq = wifiReqSeq;
            simulatorHardwareBridge.triggerWifiScanIfAllowed(true);
          }
          const btWant = rt.getIosSimulatorBtScanWantState?.() ?? 0;
          if (btWant !== this.lastBtScanWantBits) {
            this.lastBtScanWantBits = btWant;
            simulatorHardwareBridge.setBluetoothScanDemand(btWant);
          }
          return;
        }
        const statusFn = rt.getIosSimulatorStatus;
        if (!statusFn) {
          return;
        }
        const snap = JSON.parse(statusFn()) as SimulatorStatusPayload;
        if (typeof snap.displayBrightness === 'number' && typeof snap.displayBrightnessSeq === 'number' &&
          snap.displayBrightnessSeq > 0) {
          simulatorHardwareBridge.applyGuestBrightness(snap.displayBrightness, snap.displayBrightnessSeq);
        }
      } catch (_) {}
    }, 250);
  }

  private stopHardwareSyncPoller(): void {
    if (this.hwSyncTimer !== -1) {
      clearInterval(this.hwSyncTimer);
      this.hwSyncTimer = -1;
    }
  }

  private startWebViewBridgePoller(): void {
    if (this.webViewPollTimer !== -1) {
      return;
    }
    this.webViewPollTimer = setInterval(() => {
      if (!this.firstFramePresented) {
        return;
      }
      const rt = this.runtime;
      if (!rt || !rt.pollGuestSessionWebViews) {
        return;
      }
      let raw = '';
      try {
        raw = rt.pollGuestSessionWebViews(0);
      } catch (_) {
        return;
      }
      if (!raw || raw.length === 0) {
        if (this.webViews.length > 0) {
          this.webViews = [];
        }
        return;
      }
      let payload: SimWebViewPollPayload;
      try {
        payload = JSON.parse(raw) as SimWebViewPollPayload;
      } catch (_) {
        return;
      }
      const views = payload.views ?? [];
      const commands = payload.commands ?? [];
      const activeIds = new Set<number>();
      let listChanged = false;
      const nextList = this.webViews.slice();
      for (const snap of views) {
        activeIds.add(snap.id);
        let existing = nextList.find((v) => v.id === snap.id);
        if (!existing) {
          existing = new SimWebViewOverlay(snap.id);
          nextList.push(existing);
          listChanged = true;
        }
        if (Math.abs(existing.x - snap.x) > 0.25) existing.x = snap.x;
        if (Math.abs(existing.y - snap.y) > 0.25) existing.y = snap.y;
        if (Math.abs(existing.w - snap.w) > 0.25) existing.w = snap.w;
        if (Math.abs(existing.h - snap.h) > 0.25) existing.h = snap.h;
        if (existing.visible !== snap.visible) existing.visible = snap.visible;
        const nextHandlers = snap.handlers ?? [];
        if (JSON.stringify(existing.handlers) !== JSON.stringify(nextHandlers)) {
          existing.handlers = nextHandlers.slice();
        }
        const nextScripts = snap.userScripts ?? [];
        if (JSON.stringify(existing.userScripts) !== JSON.stringify(nextScripts)) {
          existing.userScripts = nextScripts.slice();
        }
      }
      const filtered = nextList.filter((v) => activeIds.has(v.id));
      if (filtered.length !== nextList.length) listChanged = true;
      if (listChanged) {
        this.webViews = filtered;
      }
      for (const view of filtered) {
        if (view.attached && view.pendingCommands.length > 0) {
          const queued = view.pendingCommands.splice(0, view.pendingCommands.length);
          for (const q of queued) {
            this.executeSimWebViewCommand(view, q);
          }
        }
      }
      for (const cmd of commands) {
        if (cmd.op === 'destroy') continue;
        const target = filtered.find((v) => v.id === cmd.id);
        if (target) {
          this.executeSimWebViewCommand(target, cmd);
        }
      }
    }, 80);
  }

  private stopWebViewBridgePoller(): void {
    if (this.webViewPollTimer !== -1) {
      clearInterval(this.webViewPollTimer);
      this.webViewPollTimer = -1;
    }
  }

  private executeSimWebViewCommand(view: SimWebViewOverlay, cmd: SimWebViewCommand): void {
    if (!view.attached) {
      view.pendingCommands.push(cmd);
      return;
    }
    const rt = this.runtime;
    try {
      if (cmd.op === 'loadUrl') {
        view.controller.loadUrl(cmd.arg1);
      } else if (cmd.op === 'loadHtml') {
        const html = injectSimShimIntoHtml(cmd.arg1, view.handlers, view.userScripts);
        view.controller.loadData(html, 'text/html', 'UTF-8', cmd.arg2 || 'about:blank');
      } else if (cmd.op === 'evalJs') {
        view.controller.runJavaScript(cmd.arg1).then((res: string) => {
          rt?.postGuestSessionWebViewEvent?.(0, 'evalResult', view.id, cmd.evalId, res ?? '', '', '', 0);
        }).catch((err: Object) => {
          rt?.postGuestSessionWebViewEvent?.(0, 'evalResult', view.id, cmd.evalId, '', '', String(err), 1);
        });
      } else if (cmd.op === 'goBack') {
        if (view.controller.accessBackward()) view.controller.backward();
      } else if (cmd.op === 'goForward') {
        if (view.controller.accessForward()) view.controller.forward();
      } else if (cmd.op === 'reload') {
        view.controller.refresh();
      } else if (cmd.op === 'stopLoading') {
        view.controller.stop();
      }
    } catch (_) {}
  }

  private describeBootError(code: string, iosRoot: string): string {
    if (code.indexOf('simulator-ios-root-not-found') >= 0 ||
        code.indexOf('missing-ios-system-targets-manifest') >= 0) {
      return `尚未准备完整系统根目录（${iosRoot}）。请先在安装器或命令行完成系统镜像准备。`;
    }
    return `iOS 模拟器启动失败：${code}`;
  }

  private handleSurfaceChanged(surfaceId: string, rect: SurfaceRect): void {
    if (surfaceId && surfaceId.length > 0) {
      this.surfaceId = surfaceId;
    }
    if (rect.surfaceWidth > 0 && rect.surfaceHeight > 0) {
      this.surfaceWidthPx = Math.round(rect.surfaceWidth);
      this.surfaceHeightPx = Math.round(rect.surfaceHeight);
      if (!this.tvExternal && this.runtime && this.surfaceId.length > 0) {
        this.runtime.attachRenderSurface(
          this.surfaceId,
          this.surfaceWidthPx,
          this.surfaceHeightPx,
          this.pixelRatio
        );
      }
    }
  }

  private bootMarkerPath(iosRoot: string): string {
    return `${iosRoot}/System/Library/Caches/harmonios/.has_completed_boot`;
  }

  private hasCompletedBootMarker(iosRoot: string): boolean {
    if (!iosRoot) {
      return false;
    }
    try {
      return fs.accessSync(this.bootMarkerPath(iosRoot));
    } catch (_) {
      return false;
    }
  }

  private markBootCompleted(): void {
    if (!this.iosRootDir) {
      return;
    }
    try {
      const dir = `${this.iosRootDir}/System/Library/Caches/harmonios`;
      if (!fs.accessSync(dir)) {
        fs.mkdirSync(dir, true);
      }
      const f = fs.openSync(this.bootMarkerPath(this.iosRootDir),
        fs.OpenMode.CREATE | fs.OpenMode.WRITE_ONLY | fs.OpenMode.TRUNC);
      try {
        fs.writeSync(f.fd, `${Date.now()}\n`);
      } finally {
        fs.closeSync(f);
      }
    } catch (_) {}
  }

  private initBootLog(filesDir: string, iosRoot: string): void {
    try {
      const dir = `${filesDir}/crash-logs`;
      if (!fs.accessSync(dir)) {
        fs.mkdirSync(dir, true);
      }
      const latest = `${dir}/boot-latest.log`;
      const prev = `${dir}/boot-prev.log`;
      try {
        if (fs.accessSync(latest)) {
          try {
            if (fs.accessSync(prev)) {
              fs.unlinkSync(prev);
            }
          } catch (_) {}
          fs.renameSync(latest, prev);
        }
      } catch (_) {}
      this.bootLogPath = latest;
      this.bootLogLines = 0;
      this.loggedExitKeys.clear();
      this.lastLoggedStage = '';
      this.lastBootErrorLogged = '';
      const f = fs.openSync(latest, fs.OpenMode.CREATE | fs.OpenMode.WRITE_ONLY | fs.OpenMode.TRUNC);
      try {
        const header = `=== Harmonios Boot Log ===\n` +
          `timeMs=${Date.now()} firstBoot=${this.isFirstBoot ? 1 : 0} watchMode=${this.isWatchMode ? 1 : 0}\n` +
          `iosRoot=${iosRoot}\n` +
          `surface=${this.surfaceWidthPx}x${this.surfaceHeightPx} ppi=${this.displayPpi}\n`;
        fs.writeSync(f.fd, header);
      } finally {
        fs.closeSync(f);
      }
      this.bootLogLines = 4;
    } catch (_) {
      this.bootLogPath = '';
    }
  }

  private appendBootLog(line: string): void {
    if (!this.bootLogPath || this.bootLogLines >= 180) {
      return;
    }
    try {
      const elapsed = this.bootStartedMs > 0 ? Date.now() - this.bootStartedMs : 0;
      const f = fs.openSync(this.bootLogPath, fs.OpenMode.CREATE | fs.OpenMode.WRITE_ONLY | fs.OpenMode.APPEND);
      try {
        fs.writeSync(f.fd, `[+${elapsed}ms] ${line}\n`);
      } finally {
        fs.closeSync(f);
      }
      this.bootLogLines += 1;
    } catch (_) {}
  }

  private recordRecentExits(snap: SimulatorStatusPayload): void {
    const exits = snap.recentExits ?? [];
    for (const e of exits) {
      const key = `${e.pid}:${e.executable}:${e.status}:${e.signal}:${e.syscall}`;
      if (this.loggedExitKeys.has(key)) {
        continue;
      }
      this.loggedExitKeys.add(key);
      this.appendBootLog(
        `EXIT pid=${e.pid} exe=${e.executable} status=${e.status} signal=${e.signal} syscall=${e.syscall}`
      );
    }
  }

  private logBootTimeoutSnapshot(snap: SimulatorStatusPayload | undefined, elapsedMs: number): void {
    const liveNames = (snap?.liveProcesses ?? [])
      .map((p: SimulatorLiveProcess) => `${p.executable}(${p.pid})`)
      .slice(0, 24)
      .join(',');
    const exits = (snap?.recentExits ?? [])
      .map((e: SimulatorExitInfo) => `${e.executable}:${e.status}/${e.signal}/sys=${e.syscall}`)
      .slice(0, 12)
      .join(',');
    const sbFlagsHex = `0x${(snap?.springBoardBootFlags ?? 0).toString(16)}`;
    this.appendBootLog(
      `BOOT_TIMEOUT stage=${this.lastBootStage} firstBoot=${this.isFirstBoot ? 1 : 0} elapsedMs=${elapsedMs} prompt=${this.bootPromptCount} frames=${snap?.presentedFrames ?? 0} sbReady=${snap?.springBoardReady ? 1 : 0} sbFlags=${sbFlagsHex} spawns=${snap?.totalSpawns ?? 0} liveCount=${snap?.liveProcessCount ?? 0} live=[${liveNames}] exits=[${exits}]`
    );
    hilog.warn(DOMAIN, TAG,
      'BOOT_TIMEOUT stage=%{public}s firstBoot=%{public}d elapsedMs=%{public}d prompt=%{public}d frames=%{public}d sbReady=%{public}d sbFlags=%{public}s live=[%{public}s] exits=[%{public}s]',
      this.lastBootStage, this.isFirstBoot ? 1 : 0, elapsedMs, this.bootPromptCount,
      snap?.presentedFrames ?? 0, snap?.springBoardReady ? 1 : 0, sbFlagsHex,
      liveNames, exits);
  }

  private launchInstallerExportLogs(snap: SimulatorStatusPayload | undefined, elapsedMs: number): void {
    this.logBootTimeoutSnapshot(snap, elapsedMs);
    const ctx = this.getUIContext().getHostContext() as common.UIAbilityContext | undefined;
    if (!ctx) {
      return;
    }
    ctx.startAbility({
      bundleName: 'fun.oboard.harmonios.installer',
      abilityName: 'InstallerAbility',
      parameters: {
        autoExportLogs: true,
        bootTimeoutStage: this.lastBootStage,
        bootTimeoutElapsedMs: elapsedMs,
        bootTimeoutFirstBoot: this.isFirstBoot,
        bootTimeoutFrames: snap?.presentedFrames ?? 0
      }
    }).catch((err: Error) => {
      hilog.error(DOMAIN, TAG, 'launchInstallerExportLogs failed: %{public}s', err?.message ?? String(err));
    });
  }

  private dismissBootTimeoutDialog(markUserDismissed: boolean): void {
    this.bootSlowDialogOpen = false;
    this.bootSlowDialogSnap = undefined;
    this.bootSlowDialogElapsedMs = 0;
    if (markUserDismissed) {
      this.bootSlowDismissed = true;
      this.nextBootPromptAtMs = 0;
    }
  }

  private showBootTimeoutDialog(snap: SimulatorStatusPayload | undefined, elapsedMs: number): void {
    if (this.bootSlowDialogOpen || this.bootSlowDismissed || this.bootCompleted) {
      return;
    }
    this.bootPromptCount += 1;
    this.logBootTimeoutSnapshot(snap, elapsedMs);
    const elapsedSec = Math.max(1, Math.round(elapsedMs / 1000));
    const stageDesc = this.firstFramePresented
      ? `已显示启动画面，但 ${this.lastBootStage} 已等待 ${elapsedSec} 秒仍未进入系统`
      : `${this.lastBootStage} 启动已超过 ${elapsedSec} 秒`;
    const firstBootNote = this.isFirstBoot ? '首次启动通常需要更长时间。' : '';
    const message = `${stageDesc}。${firstBootNote}您可以继续等待，或导出日志反馈给开发者。`;
    this.bootSlowDialogMessage = message;
    this.bootSlowDialogSnap = snap;
    this.bootSlowDialogElapsedMs = elapsedMs;
    this.bootSlowDialogOpen = true;
  }

  private startBootStatusPoller(): void {
    if (this.statusTimer !== -1) {
      return;
    }
    this.statusTimer = setInterval(() => {
      if (this.bootCompleted) {
        this.stopBootStatusPoller();
        return;
      }
      const now = Date.now();
      // Once the first frame is already visible, relax polling to 1 Hz to keep overhead near zero
      // while still watching for a stuck white Apple logo until SpringBoard reports ready.
      if (this.firstFramePresented && now - this.lastBootPollMs < 1000) {
        return;
      }
      this.lastBootPollMs = now;
      if (!this.firstFramePresented) {
        const elapsed = now - this.bootStartedMs;
        this.elapsedText = elapsed < 1000 ? `${elapsed} ms` : `${(elapsed / 1000).toFixed(2)} s`;
      }

      const statusFn = this.runtime?.getIosSimulatorStatus;
      if (!statusFn) {
        return;
      }
      try {
        const snap = JSON.parse(statusFn()) as SimulatorStatusPayload;
        const frames = snap.presentedFrames ?? 0;
        if (frames > 0 && !this.firstFramePresented) {
          this.firstFramePresented = true;
          this.appendBootLog(`FIRST_FRAME frames=${frames}`);
        }
        this.recordRecentExits(snap);
        const liveNow = snap.liveProcesses ?? [];
        let hasClockFace = false;
        if (this.isWatchMode) {
          for (const p of liveNow) {
            if (p.executable.indexOf('ClockFace') >= 0) {
              hasClockFace = true;
              break;
            }
          }
        }
        const hasSbReadyField = typeof snap.springBoardReady === 'boolean';
        const launcher = this.tvModel === 'AppleTV14,1' ? 'PineBoard' : 'BreadBoard';
        const sbReady = this.tvModel
          ? frames > 0 && liveNow.some((p: SimulatorLiveProcess) => p.executable.endsWith('/' + launcher))
          : (hasSbReadyField ? (Boolean(snap.springBoardReady) && frames > 0) : (frames > 0))
          || (this.isWatchMode && hasClockFace && frames > 0);
        if (sbReady) {
          if (!this.firstFramePresented) {
            this.firstFramePresented = true;
          }
          this.bootCompleted = true;
          this.dismissBootTimeoutDialog(false);
          this.markBootCompleted();
          const readyFlagsHex = `0x${(snap.springBoardBootFlags ?? 0).toString(16)}`;
          this.appendBootLog(
            `BOOT_READY firstBoot=${this.isFirstBoot ? 1 : 0} elapsedMs=${now - this.bootStartedMs} frames=${frames} flags=${readyFlagsHex}`
          );
          hilog.info(DOMAIN, TAG, 'BOOT_READY firstBoot=%{public}d elapsedMs=%{public}d frames=%{public}d flags=%{public}s',
            this.isFirstBoot ? 1 : 0, now - this.bootStartedMs, frames, readyFlagsHex);
          this.flushPendingOpenApp();
          this.stopBootStatusPoller();
          return;
        }
        if (snap.bootError && snap.bootError.length > 0) {
          this.bootErrorText = this.describeBootError(snap.bootError, this.iosRootDir);
          if (snap.bootError !== this.lastBootErrorLogged) {
            this.lastBootErrorLogged = snap.bootError;
            this.appendBootLog(`BOOT_ERROR code=${snap.bootError}`);
          }
          return;
        }
        if (snap.unpackingRoot) {
          this.bootWaitStartedMs = 0;
          this.nextBootPromptAtMs = 0;
          const total = snap.unpackBytesTotal ?? 0;
          const done = snap.unpackBytesDone ?? 0;
          const pct = total > 0 ? Math.min(100, Math.round((done * 100) / total)) : 0;
          this.bootPhaseText = `正在首次部署系统根目录（${pct}%）…`;
          const doneMb = Math.round(done / (1024 * 1024));
          const totalMb = Math.round(total / (1024 * 1024));
          this.bootDetailText = totalMb > 0
            ? `${doneMb} / ${totalMb} MB · ${snap.unpackEntries ?? 0} 个系统文件`
            : `已解压 ${snap.unpackEntries ?? 0} 个系统文件`;
          return;
        }
        const live = snap.liveProcesses ?? [];
        let hasBackboard = false;
        let hasSpringBoard = false;
        let hasLaunchd = false;
        for (const p of live) {
          if (p.executable.indexOf('launchd') >= 0) hasLaunchd = true;
          if (p.executable.indexOf('backboardd') >= 0) hasBackboard = true;
          if ((this.tvModel.length > 0 && p.executable.endsWith('/' + launcher)) || p.executable.indexOf('SpringBoard') >= 0 || p.executable.indexOf('Carousel') >= 0) {
            hasSpringBoard = true;
          }
        }
        if (hasSpringBoard) {
          this.lastBootStage = this.tvModel ? launcher : (this.isWatchMode ? 'Carousel' : 'SpringBoard');
          if (!this.firstFramePresented) {
            this.bootPhaseText = '正在启动系统界面…';
          }
        } else if (hasBackboard) {
          this.lastBootStage = 'backboardd';
          if (!this.firstFramePresented) {
            this.bootPhaseText = '正在初始化 backboardd 与 CARenderServer…';
          }
        } else if (hasLaunchd) {
          this.lastBootStage = 'launchd';
          if (!this.firstFramePresented) {
            this.bootPhaseText = 'launchd 正在拉起系统守护进程…';
          }
        }
        if (!this.firstFramePresented) {
          this.bootDetailText = `活跃虚拟进程 ${snap.liveProcessCount ?? 0} · 已拉起 ${snap.totalSpawns ?? 0}`;
        }
        if (this.lastBootStage !== this.lastLoggedStage) {
          this.lastLoggedStage = this.lastBootStage;
          this.appendBootLog(
            `STAGE=${this.lastBootStage} live=${snap.liveProcessCount ?? 0} spawns=${snap.totalSpawns ?? 0}`
          );
        }
        const totalSpawns = snap.totalSpawns ?? 0;
        const liveCount = snap.liveProcessCount ?? 0;
        if (this.simulatorStarted && !this.firstFramePresented && totalSpawns >= 1 && liveCount === 0) {
          if (this.deadLaunchdSinceMs === 0) {
            this.deadLaunchdSinceMs = now;
          } else if (!this.deadLaunchdReported && now - this.deadLaunchdSinceMs >= 2000) {
            this.deadLaunchdReported = true;
            const exits = snap.recentExits ?? [];
            const summary = exits.length > 0
              ? exits.slice(-2).map((e: SimulatorExitInfo) =>
                `${e.executable.split('/').pop() ?? e.executable}:${e.status}/${e.signal}`
              ).join(', ')
              : '未知原因';
            this.bootErrorText = `系统引导进程已退出（${summary}），无法继续启动。请导出日志反馈给开发者。`;
            this.appendBootLog(`LAUNCHD_EXITED spawns=${totalSpawns} liveCount=0 summary=${summary}`);
            this.showBootTimeoutDialog(snap, now - this.bootStartedMs);
          }
          return;
        }
        this.deadLaunchdSinceMs = 0;
        if (this.simulatorStarted && (hasBackboard || hasSpringBoard || hasLaunchd)) {
          if (this.bootWaitStartedMs === 0) {
            this.bootWaitStartedMs = now;
            const thresholdMs = this.isFirstBoot ? 180_000 : 60_000;
            this.nextBootPromptAtMs = now + thresholdMs;
          } else if (!this.bootSlowDialogOpen && !this.bootSlowDismissed && this.nextBootPromptAtMs > 0 && now >= this.nextBootPromptAtMs) {
            this.showBootTimeoutDialog(snap, now - this.bootWaitStartedMs);
          }
        }
      } catch (_) {}
    }, 100);
  }

  private stopBootStatusPoller(): void {
    if (this.statusTimer !== -1) {
      clearInterval(this.statusTimer);
      this.statusTimer = -1;
    }
  }

  @Builder
  private simulatorSurface() {
    XComponent({
      id: 'hm_sim_xc',
      type: XComponentType.SURFACE,
      libraryname: 'hm_load_probe',
      controller: this.xController,
    })
      .onLoad(() => {
        const sid = this.xController.getXComponentSurfaceId();
        if (sid && sid.length > 0) {
          this.surfaceId = sid;
        }
        const rect = this.xController.getXComponentSurfaceRect();
        if (rect.surfaceWidth > 0 && rect.surfaceHeight > 0) {
          this.surfaceWidthPx = Math.round(rect.surfaceWidth);
          this.surfaceHeightPx = Math.round(rect.surfaceHeight);
        }
        this.ensureSimulatorBooted();
        if (this.tvModel === 'AppleTV14,1' && this.runtime && this.surfaceId.length > 0) {
          tvOutput.allowPresentation();
        }
      })
      .onAreaChange((_oldArea: Area, newArea: Area) => {
        const w = Number(newArea.width);
        const h = Number(newArea.height);
        if (w > 0 && h > 0) {
          this.surfaceWidthVp = w;
          this.surfaceHeightVp = h;
        }
      })
      .width('100%')
      .height('100%')
      .backgroundColor('#000000')
  }

  @Builder
  private bootTimeoutDialogOverlay() {
    Stack({ alignContent: Alignment.Center }) {
      Column({ space: 14 }) {
        Text('启动时间过长')
          .fontSize(18)
          .fontWeight(FontWeight.Medium)
          .fontColor('#18191C')
          .textAlign(TextAlign.Center)
        Text(this.bootSlowDialogMessage)
          .fontSize(14)
          .lineHeight(20)
          .fontColor('#4E525A')
          .textAlign(TextAlign.Center)
        Row({ space: 12 }) {
          Button('继续等待')
            .layoutWeight(1)
            .height(40)
            .fontSize(15)
            .fontColor('#666666')
            .backgroundColor('#F1F3F5')
            .borderRadius(20)
            .onClick(() => {
              this.dismissBootTimeoutDialog(true);
            })
          Button('导出日志')
            .layoutWeight(1)
            .height(40)
            .fontSize(15)
            .fontColor('#FFFFFF')
            .backgroundColor('#0A59F7')
            .borderRadius(20)
            .onClick(() => {
              const snap = this.bootSlowDialogSnap;
              const elapsedMs = this.bootSlowDialogElapsedMs;
              this.dismissBootTimeoutDialog(true);
              this.launchInstallerExportLogs(snap, elapsedMs);
            })
        }
        .width('100%')
        .margin({ top: 4 })
      }
      .width('82%')
      .constraintSize({ maxWidth: 340 })
      .padding({ left: 22, right: 22, top: 22, bottom: 18 })
      .backgroundColor('#FFFFFF')
      .borderRadius(24)
      .shadow({ radius: 28, color: '#40000000', offsetX: 0, offsetY: 10 })
    }
    .width('100%')
    .height('100%')
    .backgroundColor('#73000000')
    .zIndex(999)
    .expandSafeArea([SafeAreaType.SYSTEM, SafeAreaType.CUTOUT],
      [SafeAreaEdge.TOP, SafeAreaEdge.BOTTOM, SafeAreaEdge.START, SafeAreaEdge.END])
  }

  build() {
    Stack({ alignContent: Alignment.Center }) {
      if (this.isWatchMode) {
        WatchShell({
          modelLabel: this.watchModelLabel,
          firstFramePresented: this.firstFramePresented,
          bootPhaseText: this.bootPhaseText,
          bootErrorText: this.bootErrorText,
          elapsedText: this.elapsedText,
          onButtonEvent: (usagePage: number, usage: number, down: boolean) => {
            this.dispatchButtonState(usagePage, usage, down);
          },
          onScrollEvent: (dx: number, dy: number) => {
            this.dispatchScroll(dx, dy);
          },
          onHaptic: (strong: boolean) => {
            this.triggerHaptic(strong);
          },
        }) {
          this.simulatorSurface()
        }
      } else if (this.isDuoMode && this.duoHostClass !== 'native-wide-fold') {
        DuoShell({
          hingeAngle: this.duoHingeAngle,
          posture: this.duoPosture,
          showBezel: this.duoShowBezel,
          frameLandscape: this.duoFrameLandscape,
          initialContainerWidthVp: this.duoContainerWidthVp,
          initialContainerHeightVp: this.duoContainerHeightVp,
          firstFramePresented: this.firstFramePresented,
          bootPhaseText: this.bootPhaseText,
          bootErrorText: this.bootErrorText,
          elapsedText: this.elapsedText,
        }) {
          this.simulatorSurface()
        }
      } else {
        PhoneShell({
          firstFramePresented: this.firstFramePresented,
          bootPhaseText: this.bootPhaseText,
          bootDetailText: this.bootDetailText,
          bootErrorText: this.bootErrorText,
          elapsedText: this.elapsedText,
          fitBootPanel: this.fitBootPanel,
          fitViewportWidth: this.fitBootPanel ? this.duoWindowViewport().width : 0,
          fitViewportHeight: this.fitBootPanel ? this.duoWindowViewport().height : 0,
          onContainerAreaChange: (w: number, h: number) => {
            if (this.fitBootPanel) {
              this.duoContainerWidthVp = w;
              this.duoContainerHeightVp = h;
            }
          },
        }) {
          if (this.tvModel.length > 0) {
            TvPanel({
              homeView: this.tvModel === 'HomeAccessory17,1',
              external: this.tvExternal,
              outputAvailable: this.tvAvailable,
              outputError: this.tvError,
              press: (code: number) => this.tvPress(code),
              touch: (phase: number, x: number, y: number) => {
                this.runtime?.dispatchIosSimulatorTouch?.(0, phase, x, y);
              }
            }) {
              this.simulatorSurface()
            }
          } else {
            this.simulatorSurface()
          }

          ForEach(this.webViews, (wv: SimWebViewOverlay) => {
            SimWebViewItem({
              item: wv,
              viewportScale: this.fitBootPanel ? this.duoWindowViewport().scale : 1,
              onPostEvent: (type: string, webViewId: number, evalId: number, arg1: string, arg2: string, arg3: string, flags: number) => {
                try {
                  this.runtime?.postGuestSessionWebViewEvent?.(0, type, webViewId, evalId, arg1, arg2, arg3, flags);
                } catch (_) {}
              },
              onExecuteCommand: (item: SimWebViewOverlay, cmd: SimWebViewCommand) => {
                this.executeSimWebViewCommand(item, cmd);
              }
            })
          }, (wv: SimWebViewOverlay) => `${wv.id}`)
        }
      }

      if (!this.tvModel && !this.isWatchMode && this.firstFramePresented && this.assistiveTouchEnabled) {
        AssistiveTouchOverlay({
          isWatchMode: this.isWatchMode,
          isDuoMode: this.isDuoMode,
          duoHingeAngle: this.duoHingeAngle,
          duoPosture: this.duoPosture,
          duoShowBezel: this.duoShowBezel,
          hostViewportW: this.hostViewportW,
          hostViewportH: this.hostViewportH,
          onDispatchSwipe: (x0: number, y0: number, x1: number, y1: number, durationMs: number, holdEndMs?: number) => {
            this.dispatchAssistiveSwipe(x0, y0, x1, y1, durationMs, holdEndMs ?? 0);
          },
          onDispatchButtonTap: (usagePage: number, usage: number, holdMs?: number) => {
            this.dispatchAssistiveButton(usagePage, usage, holdMs ?? 60);
          },
          onDispatchButtonState: (usagePage: number, usage: number, down: boolean) => {
            this.dispatchButtonState(usagePage, usage, down);
          },
          onAnimateDuoHingeTo: (targetAngle: number, targetPosture?: number) => {
            this.animateDuoHingeTo(targetAngle, targetPosture);
          },
          onSliderDuoHingeChange: (angle: number) => {
            this.stopDuoAnimation();
            this.applyDuoHingeAngle(angle, undefined, true, true);
          },
          onToggleDuoShowBezel: (show: boolean) => {
            this.duoShowBezel = show;
            try {
              (this.runtime as SimulatorHwRuntimeExports | undefined)?.setIosSimulatorDuoShowBezel?.(show);
            } catch (_) {}
          },
          onOpenInstaller: () => {
            this.openInstallerFromAssistive();
          },
          onHaptic: (strong: boolean) => {
            this.triggerHaptic(strong);
          },
          onSamplePerf: () => {
            try {
              return this.runtime?.getIosSimulatorPerfSnapshot?.() ?? '';
            } catch (_) {
              return '';
            }
          },
          onSampleStatus: () => {
            try {
              return this.runtime?.getIosSimulatorStatus?.() ?? '';
            } catch (_) {
              return '';
            }
          },
        })
      }

      if (this.bootSlowDialogOpen) {
        this.bootTimeoutDialogOverlay()
      }
    }
    .width('100%')
    .height('100%')
    .onAreaChange((_oldArea: Area, newArea: Area) => {
      const w = Number(newArea.width);
      const h = Number(newArea.height);
      if (w > 0 && h > 0) {
        this.hostViewportW = w;
        this.hostViewportH = h;
      }
    })
  }
}
