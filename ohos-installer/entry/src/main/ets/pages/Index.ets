import { bundleManager, common, Want } from '@kit.AbilityKit';
import { fileIo as fs, fileUri, picker } from '@kit.CoreFileKit';
import { BusinessError, pasteboard } from '@kit.BasicServicesKit';
import { productViewManager } from '@kit.AppGalleryKit';
import { systemShare } from '@kit.ShareKit';
import { uniformTypeDescriptor as utd } from '@kit.ArkData';
import { curves, display, SymbolGlyphModifier, window } from '@kit.ArkUI';
import {
  DEFAULT_DEVICE_MODEL,
  DEVICE_PRESETS,
  DeviceCategory,
  DevicePreset,
  findDevicePreset,
  formatAspectRatio,
  RankedDevicePreset,
  rankDevicesForHost
} from '../model/DevicePresets';
import { webview } from '@kit.ArkWeb';
import { hilog } from '@kit.PerformanceAnalysisKit';
import { CheckItemRow, SectionHeader } from '../components/CommonRows';
import { AppLanguageMode, LanguageManager } from '../utils/LanguageManager';
import {
  cancelHuaweiSign,
  cancelJob,
  closeRootfsBrowser,
  connectHdc,
  ensureTemplatesExtracted,
  exportRecentLogs,
  formatBytes,
  getSnapshot,
  getSnapshotRaw,
  importSileoDeb,
  initEngine,
  InstalledGuestItem,
  InstallerSnapshot,
  launchApp,
  listRootfsDirs,
  parseSnapshot,
  removeVmData,
  RootfsTreeEntry,
  setActiveVmContext,
  setFeatureFlags,
  setSileoEnabled,
  setTweaksEnabled,
  startFactoryReset,
  startHuaweiSign,
  startImportIpsw,
  startInstallIpa,
  startUpdateComponent,
  startUpdateRuntime,
  uninstallApp,
  UpdateComponentKind
} from '../model/InstallerBridge';
import {
  DEFAULT_IPSW_FIRMWARE,
  extractIpswFilename,
  FALLBACK_IPSW_FIRMWARES,
  FALLBACK_WATCH_FIRMWARES,
  fetchIpswFirmwares,
  filterSupportedIpswFirmwares,
  formatIpswOsName,
  formatIpswSize,
  formatIpswTitle,
  getFallbackFirmwares,
  IPSW_DEVICE_PRESETS,
  IpswDevicePreset,
  IpswFirmwareItem,
  resolveIpswDeviceId,
  resolvePreferredFirmware
} from '../model/IpswCatalog';
import {
  addVmInstance,
  isTvGuest,
  createDefaultVmRegistry,
  getActiveVm,
  loadVmRegistry,
  markVmInstalled,
  orderedVmInstances,
  removeVmInstance,
  renameVmInstance,
  resolveVmRootDir,
  saveVmRegistry,
  setActiveVm,
  syncActiveVmVersion,
  updateVmDeviceModel,
  VmInstance,
  vmOsDisplayName,
  VmOsType,
  VmRegistry,
  vmRootLabel
} from '../model/VmInstances';
import {
  AUTHOR_GITHUB_HANDLE,
  AUTHOR_GITHUB_URL,
  INSTALLER_DOMAIN as DOMAIN,
  QueuedInstallItem,
  QueueItemStatus,
  RootfsCheckState,
  RootfsVisibleNode
} from '../model/InstallerTypes';
import { EnvGridCell } from '../components/EnvGridCell';
import { ActiveVmCard } from '../components/ActiveVmCard';
import { BottomTabItem, SidebarNavItem, SidebarWizardStepItem } from '../components/NavItems';
import {
  IpswDownloadProgressCard,
  IpswDownloadStartControls,
  IpswOtherDownloadBanner
} from '../components/IpswDownloadPanel';
import { ipswDownloader, IpswDownloadSnapshot } from '../model/IpswDownloader';

@Entry
@Component
struct Index {
  @StorageLink('safeTop') safeTop: number = 0;
  @StorageLink('safeBottom') safeBottom: number = 0;
  @StorageProp('currentBreakpoint') currentBreakpoint: string = 'sm';
  @StorageLink('incomingPkgSeq') @Watch('onIncomingPkgChanged') incomingPkgSeq: number = 0;
  @StorageLink('incomingVmLaunchSeq') @Watch('onIncomingVmLaunchChanged') incomingVmLaunchSeq: number = 0;
  @StorageProp('appLanguageMode') appLanguageMode: AppLanguageMode = 'default';
  @StorageProp('appLangSeq') @Watch('onAppLangChanged') appLangSeq: number = 0;
  @State renamingVmId: string = '';
  @State renamingVmDraft: string = '';

  // Dual-mode navigation:
  // - Setup wizard (when not yet ready): setupStep 0 = 连接, 1 = 签名, 2 = 环境
  // - Daily console (when environment ready): activeTab 0 = 应用, 1 = 环境, 2 = 设置
  @State setupStep: number = 0;
  @State activeTab: number = 0;
  @State snapshot?: InstallerSnapshot = undefined;
  @State hdcAddrInput: string = '127.0.0.1:';
  @State connecting: boolean = false;
  @State authSheetVisible: boolean = false;
  @State authUrl: string = '';
  @State taskSheetVisible: boolean = false;
  @State taskDockDismissed: boolean = false;
  @State showSystemApps: boolean = false;
  @State appSearchQuery: string = '';
  @State installerVersionName: string = '1.0.0';
  @State installerVersionCode: number = 0;
  @State installQueue: QueuedInstallItem[] = [];
  @State userApps: InstalledGuestItem[] = [];
  @State systemApps: InstalledGuestItem[] = [];
  @State shortcutBusyId: string = '';
  @State jobCancelling: boolean = false;
  @State exportingLogs: boolean = false;
  @State featuresSaving: boolean = false;
  @State devicePickerVisible: boolean = false;
  @State displaySettingsVisible: boolean = false;
  @State lastNonNativeScale: number = 0.67;
  @State customResWidthText: string = '';
  @State customResHeightText: string = '';
  private navStack: NavPathStack = new NavPathStack();
  @State deviceCategoryFilter: 'all' | DeviceCategory = 'all';
  @State hostScreenW: number = 1272;
  @State hostScreenH: number = 2860;
  @State rootfsTreeSheetVisible: boolean = false;
  @State rootfsTreeLoading: boolean = false;
  @State rootfsTreeError: string = '';
  @State selectedIpsw: IpswFirmwareItem = DEFAULT_IPSW_FIRMWARE;
  @State ipswPickerVisible: boolean = false;
  @State dlSnap: IpswDownloadSnapshot = ipswDownloader.getSnapshot();
  @State ipswDeviceId: string = 'iPhone14,8';
  @State ipswList: IpswFirmwareItem[] = filterSupportedIpswFirmwares(FALLBACK_IPSW_FIRMWARES);
  @State ipswLoading: boolean = false;
  @State ipswFromNetwork: boolean = false;
  @State ipswError: string = '';
  @State vmRegistry: VmRegistry = createDefaultVmRegistry();
  @State vmManagerVisible: boolean = false;
  @State vmCreateMode: boolean = false;
  @State newVmOsType: VmOsType = 'ios';
  @State newVmName: string = '';
  @State newVmModel: string = DEFAULT_DEVICE_MODEL;
  @State rootfsTreeIpswName: string = '';
  @State rootfsTreeNodes: RootfsVisibleNode[] = [];
  @State rootfsSelectedPaths: string[] = [];
  @State launchingSimulator: boolean = false;

  private wasJobRunning: boolean = false;
  private rootfsTreeIpswFdPath: string = '';
  private rootfsChildrenCache: Map<string, RootfsTreeEntry[]> = new Map<string, RootfsTreeEntry[]>();
  private rootfsExpandedSet: Set<string> = new Set<string>();
  private rootfsLoadingSet: Set<string> = new Set<string>();

  private pollTimer: number = -1;
  private pollInFlight: boolean = false;
  private pageVisible: boolean = true;
  private lastSnapshotRaw: string = '';
  private webController: webview.WebviewController = new webview.WebviewController();
  private activeIpswFile?: fs.File = undefined;
  private engineReady: boolean = false;
  private filesDir: string = '';
  private handledIncomingSeq: number = 0;
  private nextQueueId: number = 0;
  private activeQueueItemId: number = 0;
  private activeQueueJobSubmitted: boolean = false;
  private queueAdvancing: boolean = false;
  private keepScreenOnActive: boolean = false;
  private lastPageHideAtMs: number = 0;
  private resumeVerifyInFlight: boolean = false;

  private syncKeepScreenOn(shouldKeepOn: boolean): void {
    if (this.keepScreenOnActive === shouldKeepOn) {
      return;
    }
    this.keepScreenOnActive = shouldKeepOn;
    try {
      const context = this.getUIContext().getHostContext() as common.UIAbilityContext | undefined;
      if (!context) {
        return;
      }
      window.getLastWindow(context).then((win: window.Window) => {
        win.setWindowKeepScreenOn(shouldKeepOn).catch(() => {});
      }).catch(() => {});
    } catch (_) {}
  }

  aboutToAppear(): void {
    this.pageVisible = true;
    const context = this.getUIContext().getHostContext() as common.UIAbilityContext | undefined;
    if (context) {
      ipswDownloader.attach(context, (snap: IpswDownloadSnapshot) => {
        this.dlSnap = snap;
      });
    }
    this.bootstrap();
  }

  onPageShow(): void {
    this.pageVisible = true;
    if (this.engineReady) {
      this.refreshSnapshotNow();
      const hiddenMs = this.lastPageHideAtMs > 0 ? Date.now() - this.lastPageHideAtMs : 0;
      if (hiddenMs >= 1500) {
        this.verifyConnectionOnResume();
      }
    }
  }

  onPageHide(): void {
    this.pageVisible = false;
    this.lastPageHideAtMs = Date.now();
    this.stopPolling();
  }

  aboutToDisappear(): void {
    this.pageVisible = false;
    this.stopPolling();
    this.syncKeepScreenOn(false);
    closeRootfsBrowser();
    this.closeActiveIpswFd();
  }

  private onAppLangChanged(): void {
    if (this.rootfsTreeSheetVisible && this.rootfsChildrenCache.size > 0) {
      this.rebuildRootfsVisibleNodes();
    }
  }

  private tr(res: Resource, ...args: Array<string | number>): string {
    // Reference appLangSeq so ArkTS tracks reactive re-evaluation on language switches
    const _seq = this.appLangSeq;
    try {
      const context = this.getUIContext().getHostContext() as common.UIAbilityContext | undefined;
      if (context) {
        if (args.length > 0) {
          return context.resourceManager.getStringSync(res.id, ...args);
        }
        return context.resourceManager.getStringSync(res.id);
      }
    } catch (_) {}
    return _seq >= 0 ? '' : '';
  }

  private fmtBytes(bytes: number): string {
    return formatBytes(bytes, this.tr($r('app.string.common_unknown')));
  }

  private formatSigningSummary(summary: string): string {
    if (summary === '证书与 Profile 已就绪') {
      return this.tr($r('app.string.signing_summary_ready'));
    }
    if (summary === '签名凭证未配置，请先登录华为账号自动签名或导入证书') {
      return this.tr($r('app.string.signing_summary_missing_creds'));
    }
    if (summary === '签名凭证文件缺失，请重新生成或导入') {
      return this.tr($r('app.string.signing_summary_missing_files'));
    }
    return summary;
  }

  private onSelectLanguage(mode: AppLanguageMode): void {
    if (this.appLanguageMode === mode) {
      return;
    }
    const context = this.getUIContext().getHostContext() as common.UIAbilityContext | undefined;
    if (context) {
      LanguageManager.apply(context, mode);
    }
  }

  onBackPress(): boolean {
    if (this.navStack.size() > 0) {
      this.navStack.pop();
      return true;
    }
    if (this.taskSheetVisible) {
      this.taskSheetVisible = false;
      return true;
    }
    if (this.isCriticalJobLocked()) {
      this.showToast(this.tr($r('app.string.toast_critical_job_leave')));
      return true;
    }
    return false;
  }

  private isFirmwareJobKind(kind: string): boolean {
    return kind === 'ipsw-env'
      || kind === 'update-ioscache'
      || kind === 'update-iossystm'
      || kind === 'update-sysapps'
      || kind === 'update-fonts'
      || kind === 'update-rootfs'
      || kind === 'update-runtime'
      || kind === 'update-app';
  }

  private isCriticalJobLocked(): boolean {
    return this.snapshot !== undefined
      && this.snapshot.job.running
      && this.isFirmwareJobKind(this.snapshot.job.kind);
  }

  private isConnected(): boolean {
    return this.snapshot?.device.connected ?? false;
  }

  private isEnvironmentReady(snap: InstallerSnapshot): boolean {
    return snap.device.connected
      && snap.signingReady
      && snap.device.hasLauncher
      && snap.device.hasRuntime
      && snap.device.hasIoscache
      && (snap.device.hasIossystm ?? false)
      && snap.ioscacheSoReady;
  }

  private isDailyMode(): boolean {
    // Unified multi-VM layout: always show the main 3-tab console with the VM switcher
    // at the top instead of flipping into a separate setup wizard layout.
    return true;
  }

  private recommendedSetupStep(snap: InstallerSnapshot): number {
    if (!snap.device.connected) {
      return 0;
    }
    if (!snap.signingReady) {
      return 1;
    }
    return 2;
  }

  private tryNavigateSetupStep(target: number): void {
    if (this.isCriticalJobLocked()) {
      return;
    }
    if (target <= 0) {
      this.setupStep = 0;
      return;
    }
    const snap = this.snapshot;
    if (!snap || !snap.device.connected) {
      this.setupStep = 0;
      this.showToast(this.tr($r('app.string.toast_connect_hdc_first')));
      return;
    }
    if (target >= 2 && !snap.signingReady) {
      this.setupStep = 1;
      this.showToast(this.tr($r('app.string.toast_sign_first')));
      return;
    }
    this.setupStep = target;
  }

  private closeActiveIpswFd(): void {
    if (this.activeIpswFile) {
      try {
        fs.closeSync(this.activeIpswFile);
      } catch (_) {}
      this.activeIpswFile = undefined;
    }
  }

  private async verifyConnectionOnResume(): Promise<void> {
    if (this.resumeVerifyInFlight || this.connecting || !this.engineReady) {
      return;
    }
    const snap = this.snapshot;
    if (!snap || snap.job.running || this.hasActiveInstallQueue()) {
      return;
    }
    const addr = snap.device.addr.trim();
    if (!addr) {
      return;
    }
    this.resumeVerifyInFlight = true;
    try {
      await connectHdc(addr);
      const updated = await this.refreshSnapshotNow();
      if (updated && !this.isEnvironmentReady(updated)) {
        this.setupStep = this.recommendedSetupStep(updated);
      }
    } catch (_) {
      await this.refreshSnapshotNow();
      if (!this.isConnected()) {
        this.setupStep = 0;
      }
    } finally {
      this.resumeVerifyInFlight = false;
    }
  }

  private async bootstrap(): Promise<void> {
    try {
      try {
        const selfInfo = bundleManager.getBundleInfoForSelfSync(bundleManager.BundleFlag.GET_BUNDLE_INFO_DEFAULT);
        if (selfInfo.versionName) {
          this.installerVersionName = selfInfo.versionName;
        }
        this.installerVersionCode = selfInfo.versionCode;
      } catch (_) {}
      const context = this.getUIContext().getHostContext() as common.UIAbilityContext;
      const baseFilesDir = context.getApplicationContext().filesDir;
      this.filesDir = baseFilesDir;
      this.vmRegistry = loadVmRegistry(baseFilesDir, DEFAULT_DEVICE_MODEL);
      this.syncIpswSelectionForVm(this.activeVm());
      const templatesDir = await ensureTemplatesExtracted(context);
      const snap = await initEngine(baseFilesDir, templatesDir);
      this.engineReady = true;
      this.snapshot = snap;
      if (snap.features?.deviceModel) {
        this.vmRegistry = loadVmRegistry(baseFilesDir, snap.features.deviceModel);
        this.syncIpswSelectionForVm(this.activeVm());
      }
      saveVmRegistry(baseFilesDir, this.vmRegistry);
      await this.syncActiveVmToEngine(this.activeVm());
      this.syncAppLists(snap);
      if (snap.device.addr && snap.device.addr.length > 0) {
        this.hdcAddrInput = snap.device.addr;
      }
      this.setupStep = snap.device.connected ? this.recommendedSetupStep(snap) : 0;
      this.scheduleNextPoll();

      if (snap.device.addr && snap.device.addr.length > 0 && !snap.device.connected) {
        this.connecting = true;
        try {
          await connectHdc(snap.device.addr);
          const updated = await this.refreshSnapshotNow();
          if (updated) {
            this.setupStep = this.recommendedSetupStep(updated);
          }
        } catch (_) {
          await this.refreshSnapshotNow();
          this.setupStep = 0;
        } finally {
          this.connecting = false;
        }
      }

      await this.consumePendingIncomingPackage();
      await this.consumePendingVmLaunch();
    } catch (err) {
      hilog.error(DOMAIN, 'HmInstaller', 'Bootstrap error: %{public}s', String(err));
    }
  }

  private onIncomingPkgChanged(): void {
    if (this.engineReady) {
      this.consumePendingIncomingPackage();
    }
  }

  private onIncomingVmLaunchChanged(): void {
    if (this.engineReady) {
      this.consumePendingVmLaunch();
    }
  }

  private async consumePendingVmLaunch(): Promise<void> {
    const vmId = AppStorage.get<string>('incomingVmLaunchId') ?? '';
    if (!vmId || vmId.length === 0) {
      return;
    }
    AppStorage.setOrCreate('incomingVmLaunchId', '');
    const target = this.vmRegistry.instances.find((vm: VmInstance) => vm.id === vmId);
    if (!target) {
      this.showToast('未找到对应的设备实例');
      return;
    }
    const nextReg = setActiveVm(this.vmRegistry, target.id);
    this.persistVmRegistry(nextReg);
    this.syncIpswSelectionForVm(target);
    await this.onOpenHarmonios();
  }

  private stageCliJobId(jobId: string): void {
    if (!this.filesDir || jobId.length === 0) {
      return;
    }
    try {
      const f = fs.openSync(`${this.filesDir}/cli_job_id.txt`, fs.OpenMode.CREATE | fs.OpenMode.WRITE_ONLY | fs.OpenMode.TRUNC);
      try {
        fs.writeSync(f.fd, jobId);
      } finally {
        fs.closeSync(f);
      }
    } catch (_) {}
  }

  private writeCliPreconditionError(jobId: string, kind: string, msg: string): void {
    if (!this.filesDir || jobId.length === 0) {
      return;
    }
    try {
      const payload = JSON.stringify({
        jobId,
        kind,
        running: false,
        done: true,
        ok: false,
        progress: 0,
        stage: msg,
        error: msg,
        updatedAt: Math.floor(Date.now() / 1000)
      });
      const tmp = `${this.filesDir}/cli_status.json.tmp`;
      const dst = `${this.filesDir}/cli_status.json`;
      const f = fs.openSync(tmp, fs.OpenMode.CREATE | fs.OpenMode.WRITE_ONLY | fs.OpenMode.TRUNC);
      try {
        fs.writeSync(f.fd, payload);
      } finally {
        fs.closeSync(f);
      }
      fs.renameSync(tmp, dst);
    } catch (_) {}
  }

  private async consumePendingIncomingPackage(): Promise<void> {
    const seq = AppStorage.get<number>('incomingPkgSeq') ?? 0;
    const pkgPath = AppStorage.get<string>('incomingPkgPath') ?? '';
    const cliJobId = AppStorage.get<string>('incomingCliJobId') ?? '';
    const cliAction = AppStorage.get<string>('incomingCliAction') ?? 'install';
    const autoLaunch = AppStorage.get<boolean>('incomingPkgLaunch') ?? false;
    const uninstallAppName = AppStorage.get<string>('incomingUninstallAppName') ?? '';
    const uninstallBundleId = AppStorage.get<string>('incomingUninstallBundleId') ?? '';
    const uninstallContainerUuid = AppStorage.get<string>('incomingUninstallContainerUuid') ?? '';
    const hasUninstallTarget = cliAction === 'uninstall' &&
      (pkgPath.length > 0 || uninstallBundleId.length > 0 || uninstallContainerUuid.length > 0);
    const isNoPkgCliAction = cliAction === 'updateRuntime'
      || cliAction === 'updateRuntimeOnly'
      || cliAction === 'updateApp'
      || cliAction === 'factoryReset'
      || cliAction === 'exportLogs';
    if (seq === 0 || seq === this.handledIncomingSeq ||
        (pkgPath.length === 0 && !isNoPkgCliAction && !hasUninstallTarget)) {
      return;
    }
    this.handledIncomingSeq = seq;
    AppStorage.setOrCreate('incomingPkgPath', '');
    AppStorage.setOrCreate('incomingCliJobId', '');
    AppStorage.setOrCreate('incomingCliAction', '');
    AppStorage.setOrCreate('incomingPkgLaunch', false);
    AppStorage.setOrCreate('incomingUninstallAppName', '');
    AppStorage.setOrCreate('incomingUninstallBundleId', '');
    AppStorage.setOrCreate('incomingUninstallContainerUuid', '');

    if (cliAction === 'exportLogs') {
      await this.onExportAndShareLogs();
      return;
    }

    let snap = await this.refreshSnapshotNow() ?? await getSnapshot();
    if (!snap.device.connected && this.connecting) {
      const waitDeadline = Date.now() + 15000;
      while (this.connecting && Date.now() < waitDeadline) {
        await new Promise<void>((resolve) => setTimeout(resolve, 250));
      }
      snap = await this.refreshSnapshotNow() ?? snap;
    }
    if (!snap.device.connected && snap.device.addr && snap.device.addr.length > 0 && !this.connecting) {
      this.connecting = true;
      try {
        await connectHdc(snap.device.addr);
        snap = await this.refreshSnapshotNow() ?? snap;
      } catch (_) {
      } finally {
        this.connecting = false;
      }
    }

    if (!snap.device.connected) {
      this.setupStep = 0;
      const msg = this.tr($r('app.string.toast_incoming_connect_first'));
      this.writeCliPreconditionError(cliJobId, cliAction, msg);
      this.showToast(msg);
      return;
    }
    if (cliAction === 'uninstall') {
      this.activeTab = 0;
      const label = uninstallAppName.length > 0
        ? uninstallAppName
        : (uninstallBundleId.length > 0 ? uninstallBundleId : pkgPath);
      try {
        await uninstallApp(pkgPath, uninstallBundleId, uninstallContainerUuid);
        await this.refreshSnapshotNow();
        this.showToast(this.tr($r('app.string.toast_uninstall_done'), label));
      } catch (err) {
        const msg = this.tr($r('app.string.toast_uninstall_failed'), String(err));
        this.writeCliPreconditionError(cliJobId, 'uninstall', msg);
        this.showToast(msg);
      }
      return;
    }
    if (cliAction === 'factoryReset') {
      this.activeTab = 2;
      if (snap.job.running) {
        const msg = this.tr($r('app.string.toast_job_busy'));
        this.writeCliPreconditionError(cliJobId, 'factory-reset', msg);
        this.showToast(msg);
        return;
      }
      try {
        this.stageCliJobId(cliJobId);
        startFactoryReset();
        await this.refreshSnapshotNow();
        this.showToast(this.tr($r('app.string.toast_factory_reset_started')));
      } catch (err) {
        const msg = this.tr($r('app.string.toast_factory_reset_failed'), String(err));
        this.writeCliPreconditionError(cliJobId, 'factory-reset', msg);
        this.showToast(msg);
      }
      return;
    }
    if (!snap.signingReady) {
      this.setupStep = 1;
      const msg = this.tr($r('app.string.toast_incoming_sign_first'));
      this.writeCliPreconditionError(cliJobId, cliAction, msg);
      this.showToast(msg);
      return;
    }
    if (snap.job.running) {
      const msg = this.tr($r('app.string.toast_job_busy'));
      this.writeCliPreconditionError(cliJobId, cliAction, msg);
      this.showToast(msg);
      return;
    }

    if (cliAction === 'updateRuntime') {
      this.activeTab = 1;
      try {
        this.stageCliJobId(cliJobId);
        startUpdateRuntime();
        await this.refreshSnapshotNow();
        this.showToast(this.tr($r('app.string.toast_update_runtime_started')));
      } catch (err) {
        const msg = this.tr($r('app.string.toast_update_runtime_failed'), String(err));
        this.writeCliPreconditionError(cliJobId, 'update-runtime', msg);
        this.showToast(msg);
      }
      return;
    }

    if (cliAction === 'updateApp' || cliAction === 'updateRuntimeOnly' ||
        cliAction === 'updateIoscache' || cliAction === 'updateIossystm' ||
        cliAction === 'updateSysapps' || cliAction === 'updateFonts' ||
        cliAction === 'updateRootfs') {
      const compMap: Record<string, UpdateComponentKind> = {
        'updateApp': 'app',
        'updateRuntimeOnly': 'runtime',
        'updateIoscache': 'ioscache',
        'updateIossystm': 'iossystm',
        'updateSysapps': 'sysapps',
        'updateFonts': 'fonts',
        'updateRootfs': 'rootfs'
      };
      const comp: UpdateComponentKind = compMap[cliAction];
      this.activeTab = 1;
      this.setupStep = 2;
      try {
        this.stageCliJobId(cliJobId);
        startUpdateComponent(comp, pkgPath);
        await this.refreshSnapshotNow();
        this.showToast(this.tr($r('app.string.toast_update_component_started'), comp));
      } catch (err) {
        const msg = this.tr($r('app.string.toast_update_component_failed'), comp, String(err));
        this.writeCliPreconditionError(cliJobId, `update-${comp}`, msg);
        this.showToast(msg);
      }
      return;
    }

    if (cliAction === 'importIpsw') {
      this.setupStep = 2;
      this.activeTab = 1;
      try {
        this.stageCliJobId(cliJobId);
        startImportIpsw(pkgPath);
        await this.refreshSnapshotNow();
        this.showToast(this.tr($r('app.string.toast_import_ipsw_started')));
      } catch (err) {
        const msg = this.tr($r('app.string.toast_import_ipsw_failed'), String(err));
        this.writeCliPreconditionError(cliJobId, 'ipsw-env', msg);
        this.showToast(msg);
      }
      return;
    }

    if (!snap.ioscacheSoReady) {
      this.setupStep = 2;
      const msg = this.tr($r('app.string.toast_incoming_ipsw_first'));
      this.writeCliPreconditionError(cliJobId, 'install-ipa', msg);
      this.showToast(msg);
      return;
    }

    this.activeTab = 0;
    try {
      this.stageCliJobId(cliJobId);
      startInstallIpa(pkgPath, autoLaunch);
      await this.refreshSnapshotNow();
      this.showToast(this.tr($r('app.string.toast_incoming_installing')));
    } catch (err) {
      const msg = this.tr($r('app.string.toast_install_failed'), String(err));
      this.writeCliPreconditionError(cliJobId, 'install-ipa', msg);
      this.showToast(msg);
    }
  }

  private stopPolling(): void {
    if (this.pollTimer >= 0) {
      clearTimeout(this.pollTimer);
      this.pollTimer = -1;
    }
  }

  private pollIntervalMs(): number {
    const active = this.connecting
      || this.authSheetVisible
      || this.hasActiveInstallQueue()
      || (this.snapshot?.job.running ?? false)
      || ((this.snapshot?.pendingAuthUrl.length ?? 0) > 0);
    return active ? 350 : 1500;
  }

  private applySnapshotRaw(raw: string): InstallerSnapshot | undefined {
    if (raw === this.lastSnapshotRaw && this.snapshot !== undefined) {
      return this.snapshot;
    }
    const snap = parseSnapshot(raw);
    this.lastSnapshotRaw = raw;
    this.snapshot = snap;
    const syncedVm = syncActiveVmVersion(
      this.vmRegistry,
      snap.device.installedOsVersion,
      snap.device.installedOsBuild
    );
    if (syncedVm) {
      this.persistVmRegistry(syncedVm);
      this.syncIpswSelectionForVm(this.activeVm());
    }
    const curActiveVm = this.activeVm();
    const envJustFinished = snap.job.kind === 'ipsw-env' && !snap.job.running && snap.job.done && snap.job.ok;
    const activeReady = (snap.device.connected
      && snap.device.hasLauncher
      && snap.device.hasRuntime
      && snap.device.hasIoscache
      && (snap.device.hasIossystm ?? false))
      || envJustFinished;
    if (!curActiveVm.installed && (activeReady || snap.ioscacheSoReady)) {
      const marked = markVmInstalled(this.vmRegistry, curActiveVm.id, true);
      if (marked) {
        this.persistVmRegistry(marked);
      }
    }
    this.syncAppLists(snap);
    this.syncKeepScreenOn(snap.job.running || this.hasActiveInstallQueue());

    if (snap.pendingAuthUrl && snap.pendingAuthUrl.length > 0 && snap.pendingAuthUrl !== this.authUrl) {
      this.authUrl = snap.pendingAuthUrl;
      this.authSheetVisible = true;
    } else if (!snap.pendingAuthUrl && this.authSheetVisible) {
      this.authSheetVisible = false;
      this.authUrl = '';
    }

    if (snap.job.running) {
      this.wasJobRunning = true;
      this.taskDockDismissed = false;
    } else if (this.wasJobRunning && !snap.job.running) {
      this.wasJobRunning = false;
      this.jobCancelling = false;
      if (snap.job.done && snap.job.ok) {
        if (snap.job.kind !== 'install-ipa' || !this.hasActiveInstallQueue()) {
          this.showToast(snap.job.stage || this.tr($r('app.string.toast_job_done')));
        }
      } else if (snap.job.done && snap.job.cancelled) {
        this.showToast(this.tr($r('app.string.toast_job_cancelled')));
      }
    }

    if (!snap.job.running && !this.connecting && !this.isEnvironmentReady(snap)) {
      const rec = this.recommendedSetupStep(snap);
      if (!snap.device.connected) {
        this.setupStep = 0;
      } else if (this.setupStep < rec && rec === 2 && snap.signingReady) {
        this.setupStep = 2;
      }
    }

    if (!snap.job.running && !this.rootfsTreeSheetVisible && this.activeIpswFile) {
      this.closeActiveIpswFd();
    }

    if (this.activeQueueItemId > 0 && this.activeQueueJobSubmitted &&
        snap.job.kind === 'install-ipa' && !snap.job.running && snap.job.done) {
      this.onActiveQueueItemFinished(snap.job.ok, snap.job.error);
    } else if (this.activeQueueItemId === 0 && !this.queueAdvancing &&
        !snap.job.running && this.hasPendingInstallQueue()) {
      setTimeout(() => {
        this.advanceInstallQueue();
      }, 0);
    }
    return snap;
  }

  private scheduleNextPoll(): void {
    this.stopPolling();
    if (!this.pageVisible || !this.engineReady) {
      return;
    }
    this.pollTimer = setTimeout(() => {
      this.pollTimer = -1;
      this.pollOnce();
    }, this.pollIntervalMs());
  }

  private async pollOnce(): Promise<void> {
    if (this.pollInFlight || !this.engineReady) {
      return;
    }
    this.pollInFlight = true;
    try {
      const raw = await getSnapshotRaw();
      this.applySnapshotRaw(raw);
    } catch (_) {
    } finally {
      this.pollInFlight = false;
      if (this.pageVisible && this.engineReady) {
        this.scheduleNextPoll();
      }
    }
  }

  private async refreshSnapshotNow(): Promise<InstallerSnapshot | undefined> {
    if (!this.engineReady) {
      return undefined;
    }
    this.stopPolling();
    try {
      const raw = await getSnapshotRaw();
      return this.applySnapshotRaw(raw);
    } catch (_) {
      return this.snapshot;
    } finally {
      if (this.pageVisible && this.engineReady) {
        this.scheduleNextPoll();
      }
    }
  }

  private showToast(msg: string): void {
    try {
      this.getUIContext().getPromptAction().showToast({ message: msg, duration: 2500 });
    } catch (_) {}
  }

  private async onConnectHdc(): Promise<void> {
    if (this.connecting) {
      return;
    }
    const addr = this.hdcAddrInput.trim();
    if (!addr || addr.endsWith(':')) {
      this.showToast(this.tr($r('app.string.toast_hdc_addr_invalid')));
      return;
    }
    try {
      this.getUIContext().getFocusController().clearFocus();
    } catch (_) {}
    this.connecting = true;
    try {
      const dev = await connectHdc(addr);
      if (dev.addr && dev.addr.length > 0) {
        this.hdcAddrInput = dev.addr;
      }
      const updated = await this.refreshSnapshotNow();
      this.showToast(this.tr($r('app.string.toast_hdc_connected'), dev.model));
      if (updated && !this.isEnvironmentReady(updated)) {
        this.setupStep = this.recommendedSetupStep(updated);
      }
    } catch (err) {
      this.showToast(String(err));
    } finally {
      this.connecting = false;
    }
  }

  private async onStartHuaweiSign(): Promise<void> {
    try {
      startHuaweiSign();
      await this.refreshSnapshotNow();
    } catch (err) {
      this.showToast(String(err));
    }
  }

  private onCopyIpswUrl(): void {
    try {
      const data = pasteboard.createData(pasteboard.MIMETYPE_TEXT_PLAIN, this.selectedIpsw.url);
      pasteboard.getSystemPasteboard().setDataSync(data);
      this.showToast(this.tr($r('app.string.toast_ipsw_url_copied')));
    } catch (err) {
      this.showToast(this.tr($r('app.string.toast_copy_failed'), String(err)));
    }
  }

  private openIpswPicker(): void {
    this.syncIpswSelectionForVm(this.activeVm());
    this.ipswPickerVisible = true;
    this.loadIpswCatalog(this.ipswDeviceId, false);
  }

  private async loadIpswCatalog(deviceId: string, forceRefresh: boolean): Promise<void> {
    this.ipswDeviceId = deviceId;
    this.ipswList = getFallbackFirmwares(deviceId);
    this.ipswFromNetwork = false;
    this.ipswLoading = this.ipswList.length === 0;
    this.ipswError = '';
    try {
      const res = await fetchIpswFirmwares(deviceId, forceRefresh);
      if (this.ipswDeviceId !== deviceId) {
        return;
      }
      if (res.items.length > 0) {
        this.ipswList = res.items;
        this.ipswFromNetwork = res.fromNetwork;
      }
      this.ipswError = res.error ?? '';
    } catch (err) {
      if (this.ipswDeviceId === deviceId) {
        this.ipswError = String(err);
      }
    } finally {
      if (this.ipswDeviceId === deviceId) {
        this.ipswLoading = false;
      }
    }
  }

  private selectIpswFirmware(item: IpswFirmwareItem): void {
    this.selectedIpsw = item;
    this.ipswPickerVisible = false;
    ipswDownloader.syncCompletedForFirmware(item.url, item.filesize);
  }

  private persistVmRegistry(next: VmRegistry): void {
    this.vmRegistry = next;
    saveVmRegistry(this.filesDir, next);
  }

  private activeVm(): VmInstance {
    return getActiveVm(this.vmRegistry);
  }

  private isActiveVmInstalled(): boolean {
    const vm = this.activeVm();
    if (this.snapshot && this.snapshot.device.connected) {
      return this.snapshot.device.hasLauncher
        && this.snapshot.device.hasRuntime
        && this.snapshot.device.hasIoscache
        && (this.snapshot.device.hasIossystm ?? false);
    }
    return vm.installed || (this.snapshot?.ioscacheSoReady === true);
  }

  private isTvInstance(): boolean {
    return isTvGuest(this.activeVm().osType);
  }

  private isActiveVmWatch(): boolean {
    return this.activeVm().osType === 'watch';
  }

  private activeVmOsName(): string {
    return vmOsDisplayName(this.activeVm().osType);
  }

  private activeVmDeviceModel(): string {
    const vm = this.activeVm();
    return vm.deviceModel || (vm.osType === 'watch' ? 'Watch7,1' : (vm.osType === 'ipados' ? 'iPad16,1' : DEFAULT_DEVICE_MODEL));
  }

  private activeVmUserApps(): InstalledGuestItem[] {
    return this.isActiveVmInstalled() ? this.userApps : [];
  }

  private activeVmSystemApps(): InstalledGuestItem[] {
    return this.isActiveVmInstalled() ? this.systemApps : [];
  }

  private async syncActiveVmToEngine(vm: VmInstance): Promise<void> {
    try {
      await setActiveVmContext(resolveVmRootDir(vm), vm.osType);
      await this.refreshSnapshotNow();
    } catch (_) {}
  }

  private syncIpswSelectionForVm(vm: VmInstance): void {
    const targetDevice = resolveIpswDeviceId(vm.osType, vm.deviceModel);
    this.ipswDeviceId = targetDevice;
    if (this.selectedIpsw.identifier !== targetDevice) {
      const preferred = resolvePreferredFirmware(targetDevice, vm.ipswBuild);
      if (preferred) {
        this.selectedIpsw = preferred;
      }
    }
    ipswDownloader.syncCompletedForFirmware(this.selectedIpsw.url, this.selectedIpsw.filesize);
  }

  private onSelectVm(vm: VmInstance): void {
    this.persistVmRegistry(setActiveVm(this.vmRegistry, vm.id));
    this.syncIpswSelectionForVm(vm);
    this.appSearchQuery = '';
    this.vmManagerVisible = false;
    this.syncActiveVmToEngine(vm);
    this.showToast(`已切换至：${vm.name}`);
  }

  private onRemoveVm(vm: VmInstance): void {
    if (this.vmRegistry.instances.length <= 1) {
      this.showToast('至少保留一个虚拟机实例');
      return;
    }
    const targetRoot = resolveVmRootDir(vm);
    const next = removeVmInstance(this.vmRegistry, vm.id);
    this.persistVmRegistry(next);
    removeVmData(targetRoot).then(() => {
      this.syncActiveVmToEngine(getActiveVm(next));
    }).catch(() => {
      this.syncActiveVmToEngine(getActiveVm(next));
    });
    this.showToast(`已移除虚拟机并清理独立数据：${vm.name}`);
  }

  private onCreateVm(): void {
    const modelOptions = this.newVmModelOptions();
    const model = modelOptions.some((p) => p.model === this.newVmModel)
      ? this.newVmModel
      : (modelOptions[0]?.model ?? DEFAULT_DEVICE_MODEL);
    const targetDevice = resolveIpswDeviceId(this.newVmOsType, model);
    const preferred = resolvePreferredFirmware(targetDevice);
    const next = addVmInstance(
      this.vmRegistry,
      this.newVmName,
      this.newVmOsType,
      model,
      preferred ? preferred.version : this.selectedIpsw.version,
      preferred ? preferred.buildId : this.selectedIpsw.buildId
    );
    this.persistVmRegistry(next);
    const createdVm = getActiveVm(next);
    this.syncIpswSelectionForVm(createdVm);
    this.syncActiveVmToEngine(createdVm);
    this.newVmName = '';
    this.vmCreateMode = false;
    this.showToast('已创建独立模拟器并切换为当前选中');
  }

  private onInstallImageForVm(vm: VmInstance): void {
    this.persistVmRegistry(setActiveVm(this.vmRegistry, vm.id));
    this.syncActiveVmToEngine(vm);
    this.vmManagerVisible = false;
    this.activeTab = 1;
    this.syncIpswSelectionForVm(vm);
    this.ipswPickerVisible = true;
    this.loadIpswCatalog(this.ipswDeviceId, false);
  }

  private async onLaunchVm(vm: VmInstance): Promise<void> {
    this.persistVmRegistry(setActiveVm(this.vmRegistry, vm.id));
    await this.syncActiveVmToEngine(vm);
    if (!this.isActiveVmInstalled()) {
      this.onInstallImageForVm(vm);
      return;
    }
    this.vmManagerVisible = false;
    await this.onOpenHarmonios();
  }

  private newVmModelOptions(): DevicePreset[] {
    if (isTvGuest(this.newVmOsType)) {
      return DEVICE_PRESETS.filter((p: DevicePreset) => p.category === this.newVmOsType);
    }
    if (this.newVmOsType === 'watch') {
      return DEVICE_PRESETS.filter((p: DevicePreset) => p.category === 'watch');
    }
    if (this.newVmOsType === 'ipados') {
      return DEVICE_PRESETS.filter((p: DevicePreset) => p.category === 'ipad');
    }
    return DEVICE_PRESETS.filter((p: DevicePreset) => p.category === 'iphone');
  }

  private onOpenUrl(url: string): void {
    try {
      const context = this.getUIContext().getHostContext() as common.UIAbilityContext;
      const want: Want = {
        action: 'ohos.want.action.viewData',
        entities: ['entity.system.browsable'],
        uri: url
      };
      context.startAbility(want).catch((err: Error) => {
        this.showToast(this.tr($r('app.string.toast_open_browser_failed'), err.message));
      });
    } catch (err) {
      this.showToast(this.tr($r('app.string.toast_open_browser_failed'), String(err)));
    }
  }

  private onOpenIpswDownload(): void {
    this.onOpenUrl(this.selectedIpsw.url);
  }

  private onSetDownloadConnections(count: number): void {
    ipswDownloader.setConnections(count);
  }

  private isDownloadingSelectedIpsw(): boolean {
    return this.dlSnap.phase !== 'idle' && this.dlSnap.url.length > 0 &&
      this.dlSnap.url === this.selectedIpsw.url;
  }

  private isDownloadingOtherIpsw(): boolean {
    return this.dlSnap.phase !== 'idle' && this.dlSnap.url.length > 0 &&
      this.dlSnap.url !== this.selectedIpsw.url;
  }

  private isOtherDownloadBusy(): boolean {
    return this.isDownloadingOtherIpsw() &&
      (this.dlSnap.phase === 'downloading' || this.dlSnap.phase === 'probing' ||
        this.dlSnap.phase === 'verifying');
  }

  private onStartBuiltInDownload(): void {
    if (!this.selectedIpsw.url) {
      this.showToast('当前固件缺少下载地址');
      return;
    }
    if (this.isOtherDownloadBusy()) {
      this.showToast(`当前正在下载 ${this.dlSnap.fileName}，请先暂停或取消`);
      return;
    }
    ipswDownloader.start(
      this.selectedIpsw.url,
      this.selectedIpsw.filesize,
      this.dlSnap.connections
    ).catch((err: Error) => {
      this.showToast(`启动下载失败: ${String(err)}`);
    });
  }

  private async onInstallDownloadedIpsw(): Promise<void> {
    if (!this.dlSnap.localPath) return;
    try {
      this.closeActiveIpswFd();
      this.jobCancelling = false;
      this.taskDockDismissed = false;
      const vm = this.activeVm();
      const targetRootDir = resolveVmRootDir(vm);
      const targetLabel = vmOsDisplayName(vm.osType);
      startImportIpsw(this.dlSnap.localPath, targetRootDir, targetLabel);
      await this.refreshSnapshotNow();
    } catch (err) {
      this.showToast(this.tr($r('app.string.toast_import_ipsw_failed'), String(err)));
    }
  }

  private async onPickAndImportIpsw(): Promise<void> {
    try {
      const context = this.getUIContext().getHostContext() as common.UIAbilityContext;
      const options = new picker.DocumentSelectOptions();
      options.fileSuffixFilters = this.activeVm().osType === 'tvos'
        ? ['Apple Firmware|.ipsw,.aea']
        : ['iOS Firmware|.ipsw'];
      options.maxSelectNumber = 1;
      const uris = await new picker.DocumentViewPicker(context).select(options);
      if (uris.length === 0) {
        return;
      }
      this.closeActiveIpswFd();
      const opened = fs.openSync(uris[0], fs.OpenMode.READ_ONLY);
      this.activeIpswFile = opened;
      const fdPath = `/proc/self/fd/${opened.fd}`;
      this.jobCancelling = false;
      this.taskDockDismissed = false;
      const vm = this.activeVm();
      const targetRootDir = resolveVmRootDir(vm);
      const targetLabel = vmOsDisplayName(vm.osType);
      startImportIpsw(fdPath, targetRootDir, targetLabel);
      await this.refreshSnapshotNow();
    } catch (err) {
      this.closeActiveIpswFd();
      this.showToast(this.tr($r('app.string.toast_import_ipsw_failed'), String(err)));
    }
  }

  private async onCancelCurrentJob(): Promise<void> {
    if (this.jobCancelling || !this.snapshot?.job.running) {
      return;
    }
    this.jobCancelling = true;
    try {
      cancelJob();
      await this.refreshSnapshotNow();
    } catch (err) {
      this.jobCancelling = false;
      this.showToast(this.tr($r('app.string.toast_cancel_failed'), String(err)));
    }
  }

  private async onUpdateRuntime(): Promise<void> {
    try {
      this.jobCancelling = false;
      this.taskDockDismissed = false;
      startUpdateRuntime();
      await this.refreshSnapshotNow();
    } catch (err) {
      this.showToast(String(err));
    }
  }

  private async onUpdateSingleComponent(comp: UpdateComponentKind): Promise<void> {
    if (!this.snapshot || !this.snapshot.device.connected || !this.snapshot.signingReady || this.snapshot.job.running) {
      return;
    }
    try {
      this.jobCancelling = false;
      this.taskDockDismissed = false;
      startUpdateComponent(comp, '');
      await this.refreshSnapshotNow();
    } catch (err) {
      this.showToast(this.tr($r('app.string.toast_update_failed'), String(err)));
    }
  }

  private async onPickIpswAndUpdateComponent(comp: UpdateComponentKind): Promise<void> {
    if (!this.snapshot || !this.snapshot.device.connected || !this.snapshot.signingReady || this.snapshot.job.running) {
      return;
    }
    try {
      if (this.dlSnap.phase === 'completed' && this.dlSnap.localPath) {
        this.closeActiveIpswFd();
        this.jobCancelling = false;
        this.taskDockDismissed = false;
        startUpdateComponent(comp, this.dlSnap.localPath);
        await this.refreshSnapshotNow();
        return;
      }
      const context = this.getUIContext().getHostContext() as common.UIAbilityContext;
      const options = new picker.DocumentSelectOptions();
      options.fileSuffixFilters = this.activeVm().osType === 'tvos'
        ? ['Apple Firmware|.ipsw,.aea']
        : ['iOS Firmware|.ipsw'];
      options.maxSelectNumber = 1;
      const uris = await new picker.DocumentViewPicker(context).select(options);
      if (uris.length === 0) {
        return;
      }
      this.closeActiveIpswFd();
      const opened = fs.openSync(uris[0], fs.OpenMode.READ_ONLY);
      this.activeIpswFile = opened;
      const fdPath = `/proc/self/fd/${opened.fd}`;
      this.jobCancelling = false;
      this.taskDockDismissed = false;
      startUpdateComponent(comp, fdPath);
      await this.refreshSnapshotNow();
    } catch (err) {
      this.closeActiveIpswFd();
      this.showToast(this.tr($r('app.string.toast_update_component_failed'), comp, String(err)));
    }
  }

  private rootfsDirHint(path: string): string {
    switch (path) {
      case 'Applications': return this.tr($r('app.string.rootfs_hint_applications'));
      case 'System': return this.tr($r('app.string.rootfs_hint_system'));
      case 'System/Library': return this.tr($r('app.string.rootfs_hint_system_library'));
      case 'System/Library/Fonts': return this.tr($r('app.string.rootfs_hint_fonts'));
      case 'System/Library/CoreServices': return this.tr($r('app.string.rootfs_hint_core_services'));
      case 'System/Library/Frameworks': return this.tr($r('app.string.rootfs_hint_frameworks'));
      case 'System/Library/PrivateFrameworks': return this.tr($r('app.string.rootfs_hint_private_frameworks'));
      case 'System/Library/ExtensionKit': return this.tr($r('app.string.rootfs_hint_extension_kit'));
      case 'System/Library/PreferenceBundles': return this.tr($r('app.string.rootfs_hint_preference_bundles'));
      case 'System/Library/Audio': return this.tr($r('app.string.rootfs_hint_audio'));
      case 'System/Library/TextInput': return this.tr($r('app.string.rootfs_hint_text_input'));
      case 'usr': return this.tr($r('app.string.rootfs_hint_usr'));
      case 'usr/lib': return this.tr($r('app.string.rootfs_hint_usr_lib'));
      case 'usr/libexec': return this.tr($r('app.string.rootfs_hint_usr_libexec'));
      case 'usr/share': return this.tr($r('app.string.rootfs_hint_usr_share'));
      case 'private': return this.tr($r('app.string.rootfs_hint_private'));
      case 'private/etc': return this.tr($r('app.string.rootfs_hint_private_etc'));
      case 'private/var': return this.tr($r('app.string.rootfs_hint_private_var'));
      case 'Library': return this.tr($r('app.string.rootfs_hint_library'));
      case 'bin':
      case 'sbin': return this.tr($r('app.string.rootfs_hint_bin'));
      default: return '';
    }
  }

  private isPathCoveredBySelected(target: string, selected: string[]): boolean {
    for (let i = 0; i < selected.length; i++) {
      const s = selected[i];
      if (target === s || target.startsWith(`${s}/`)) {
        return true;
      }
    }
    return false;
  }

  private getRootfsNodeCheckState(path: string): RootfsCheckState {
    if (this.isPathCoveredBySelected(path, this.rootfsSelectedPaths)) {
      return 'checked';
    }
    const prefix = `${path}/`;
    for (let i = 0; i < this.rootfsSelectedPaths.length; i++) {
      if (this.rootfsSelectedPaths[i].startsWith(prefix)) {
        return 'partial';
      }
    }
    return 'unchecked';
  }

  private isAllTopLevelRootfsSelected(): boolean {
    const roots = this.rootfsChildrenCache.get('');
    if (!roots || roots.length === 0) {
      return false;
    }
    for (let i = 0; i < roots.length; i++) {
      if (!this.isPathCoveredBySelected(roots[i].path, this.rootfsSelectedPaths)) {
        return false;
      }
    }
    return true;
  }

  private rebuildRootfsVisibleNodes(): void {
    const out: RootfsVisibleNode[] = [];
    const appendLevel = (parentPath: string, depth: number): void => {
      const list = this.rootfsChildrenCache.get(parentPath);
      if (!list) {
        return;
      }
      for (let i = 0; i < list.length; i++) {
        const item = list[i];
        const expanded = this.rootfsExpandedSet.has(item.path);
        const loading = this.rootfsLoadingSet.has(item.path);
        out.push({
          path: item.path,
          name: item.name,
          depth,
          hasChildren: item.hasChildren,
          expanded,
          loading,
          checkState: this.getRootfsNodeCheckState(item.path),
          hint: this.rootfsDirHint(item.path)
        });
        if (expanded && !loading) {
          appendLevel(item.path, depth + 1);
        }
      }
    };
    appendLevel('', 0);
    this.rootfsTreeNodes = out;
  }

  private toggleRootfsNodeSelection(path: string): void {
    const state = this.getRootfsNodeCheckState(path);
    if (state !== 'checked') {
      const prefix = `${path}/`;
      const next: string[] = [];
      for (let i = 0; i < this.rootfsSelectedPaths.length; i++) {
        const s = this.rootfsSelectedPaths[i];
        if (s !== path && !s.startsWith(prefix)) {
          next.push(s);
        }
      }
      next.push(path);
      next.sort();
      this.rootfsSelectedPaths = next;
      this.rebuildRootfsVisibleNodes();
      return;
    }

    if (this.rootfsSelectedPaths.includes(path)) {
      this.rootfsSelectedPaths = this.rootfsSelectedPaths.filter((s: string) => s !== path);
      this.rebuildRootfsVisibleNodes();
      return;
    }

    let ancestor = '';
    for (let i = 0; i < this.rootfsSelectedPaths.length; i++) {
      const s = this.rootfsSelectedPaths[i];
      if (path.startsWith(`${s}/`)) {
        ancestor = s;
        break;
      }
    }
    if (!ancestor) {
      return;
    }

    const next: string[] = this.rootfsSelectedPaths.filter((s: string) => s !== ancestor);
    const ancParts = ancestor.split('/');
    const targetParts = path.split('/');
    let cur = ancestor;
    for (let idx = ancParts.length; idx < targetParts.length; idx++) {
      const nextStep = `${cur}/${targetParts[idx]}`;
      const children = this.rootfsChildrenCache.get(cur) ?? [];
      for (let j = 0; j < children.length; j++) {
        if (children[j].path !== nextStep) {
          next.push(children[j].path);
        }
      }
      cur = nextStep;
    }
    next.sort();
    this.rootfsSelectedPaths = next;
    this.rebuildRootfsVisibleNodes();
  }

  private async onToggleExpandRootfsNode(node: RootfsVisibleNode): Promise<void> {
    if (!node.hasChildren || this.rootfsLoadingSet.has(node.path)) {
      return;
    }
    if (this.rootfsExpandedSet.has(node.path)) {
      this.rootfsExpandedSet.delete(node.path);
      this.rebuildRootfsVisibleNodes();
      return;
    }
    this.rootfsExpandedSet.add(node.path);
    if (this.rootfsChildrenCache.has(node.path)) {
      this.rebuildRootfsVisibleNodes();
      return;
    }
    this.rootfsLoadingSet.add(node.path);
    this.rebuildRootfsVisibleNodes();
    try {
      const entries = await listRootfsDirs(this.rootfsTreeIpswFdPath, node.path);
      this.rootfsChildrenCache.set(node.path, entries);
    } catch (err) {
      this.rootfsExpandedSet.delete(node.path);
      this.showToast(this.tr($r('app.string.toast_rootfs_read_dir_failed'), String(err)));
    } finally {
      this.rootfsLoadingSet.delete(node.path);
      this.rebuildRootfsVisibleNodes();
    }
  }

  private onSelectAllRootfsTopLevel(): void {
    const roots = this.rootfsChildrenCache.get('') ?? [];
    this.rootfsSelectedPaths = roots.map((e: RootfsTreeEntry) => e.path);
    this.rebuildRootfsVisibleNodes();
  }

  private onClearRootfsSelection(): void {
    this.rootfsSelectedPaths = [];
    this.rebuildRootfsVisibleNodes();
  }

  private onDismissRootfsTreePicker(releaseIpswFd: boolean): void {
    this.rootfsTreeSheetVisible = false;
    this.rootfsTreeLoading = false;
    this.rootfsTreeError = '';
    this.rootfsTreeNodes = [];
    this.rootfsSelectedPaths = [];
    this.rootfsChildrenCache.clear();
    this.rootfsExpandedSet.clear();
    this.rootfsLoadingSet.clear();
    closeRootfsBrowser();
    if (releaseIpswFd) {
      this.rootfsTreeIpswFdPath = '';
      this.closeActiveIpswFd();
    }
  }

  private async onOpenRootfsTreePicker(): Promise<void> {
    if (!this.snapshot || !this.snapshot.device.connected || !this.snapshot.signingReady || this.snapshot.job.running) {
      return;
    }
    try {
      let targetPath = '';
      let displayName = '';
      if (this.dlSnap.phase === 'completed' && this.dlSnap.localPath) {
        closeRootfsBrowser();
        this.closeActiveIpswFd();
        targetPath = this.dlSnap.localPath;
        displayName = this.dlSnap.fileName || this.extractDisplayName(this.dlSnap.localPath);
      } else {
        const context = this.getUIContext().getHostContext() as common.UIAbilityContext;
        const options = new picker.DocumentSelectOptions();
        options.fileSuffixFilters = ['iOS Firmware|.ipsw'];
        options.maxSelectNumber = 1;
        const uris = await new picker.DocumentViewPicker(context).select(options);
        if (uris.length === 0) {
          return;
        }
        closeRootfsBrowser();
        this.closeActiveIpswFd();
        const opened = fs.openSync(uris[0], fs.OpenMode.READ_ONLY);
        this.activeIpswFile = opened;
        targetPath = `/proc/self/fd/${opened.fd}`;
        displayName = this.extractDisplayName(uris[0]);
      }
      this.rootfsTreeIpswFdPath = targetPath;
      this.rootfsTreeIpswName = displayName;
      this.rootfsChildrenCache.clear();
      this.rootfsExpandedSet.clear();
      this.rootfsLoadingSet.clear();
      this.rootfsTreeNodes = [];
      this.rootfsSelectedPaths = [];
      this.rootfsTreeError = '';
      this.rootfsTreeLoading = true;
      this.rootfsTreeSheetVisible = true;

      const entries = await listRootfsDirs(targetPath, '');
      this.rootfsChildrenCache.set('', entries);
      this.rebuildRootfsVisibleNodes();
      this.rootfsTreeLoading = false;
    } catch (err) {
      this.rootfsTreeLoading = false;
      this.rootfsTreeError = this.tr($r('app.string.sheet_rootfs_read_failed'), String(err));
    }
  }

  private async onConfirmRootfsTreeRebuild(): Promise<void> {
    if (this.rootfsSelectedPaths.length === 0 || !this.rootfsTreeIpswFdPath) {
      this.showToast(this.tr($r('app.string.toast_rootfs_select_at_least_one')));
      return;
    }
    const fdPath = this.rootfsTreeIpswFdPath;
    const isFull = this.isAllTopLevelRootfsSelected();
    const pathsToRun: string[] = isFull ? [] : this.rootfsSelectedPaths.slice();
    this.onDismissRootfsTreePicker(false);
    try {
      this.jobCancelling = false;
      this.taskDockDismissed = false;
      startUpdateComponent('rootfs', fdPath, pathsToRun);
      await this.refreshSnapshotNow();
    } catch (err) {
      this.closeActiveIpswFd();
      this.showToast(this.tr($r('app.string.toast_rootfs_rebuild_failed'), String(err)));
    }
  }

  private onConfirmFactoryReset(): void {
    if (!this.snapshot || !this.snapshot.device.connected) {
      this.showToast(this.tr($r('app.string.toast_connect_hdc_first')));
      return;
    }
    if (this.snapshot.job.running) {
      this.showToast(this.tr($r('app.string.toast_job_busy')));
      return;
    }
    const vm = this.activeVm();
    if (!this.isActiveVmInstalled()) {
      this.showToast(`「${vm.name}」尚未安装，无需恢复出厂设置`);
      return;
    }
    const targetMsg = `将重置「${vm.name}」（${this.activeVmOsName()} ${vm.ipswVersion}）的用户数据、应用容器与缓存，系统镜像文件会保留，其他虚拟机实例不受影响。`;
    this.getUIContext().showAlertDialog({
      title: `恢复「${vm.name}」出厂设置？`,
      message: targetMsg,
      autoCancel: true,
      alignment: DialogAlignment.Center,
      primaryButton: {
        value: $r('app.string.common_cancel'),
        action: () => {}
      },
      secondaryButton: {
        value: $r('app.string.settings_factory_reset_btn'),
        fontColor: $r('app.color.status_danger'),
        action: () => {
          this.onFactoryReset(vm);
        }
      }
    });
  }

  private async onFactoryReset(targetVm?: VmInstance): Promise<void> {
    const vm = targetVm ?? this.activeVm();
    try {
      await this.syncActiveVmToEngine(vm);
      this.taskDockDismissed = false;
      startFactoryReset();
      await this.refreshSnapshotNow();
      this.showToast(this.tr($r('app.string.toast_factory_reset_started')));
    } catch (err) {
      this.showToast(this.tr($r('app.string.toast_factory_reset_failed'), String(err)));
    }
  }

  private onRequestSileoToggle(wantOn: boolean): void {
    const jb = this.snapshot?.jailbreak;
    const currentOn = jb?.sileoEnabled ?? false;
    if (wantOn === currentOn) {
      return;
    }
    if (!this.snapshot || !this.snapshot.device.connected) {
      this.showToast(this.tr($r('app.string.toast_connect_hdc_first')));
      return;
    }
    if (this.snapshot.job.running) {
      this.showToast(this.tr($r('app.string.toast_job_busy')));
      return;
    }
    if (!wantOn) {
      this.applySileoEnabled(false);
      return;
    }
    const alreadyThere = (jb?.bootstrapInstalled ?? false) || (jb?.downloadsReady ?? false);
    this.getUIContext().showAlertDialog({
      title: $r('app.string.dialog_sileo_title'),
      message: alreadyThere
        ? $r('app.string.dialog_sileo_msg_existing')
        : $r('app.string.dialog_sileo_msg_fresh'),
      autoCancel: true,
      alignment: DialogAlignment.Center,
      primaryButton: {
        value: $r('app.string.common_cancel'),
        action: () => {}
      },
      secondaryButton: {
        value: $r('app.string.common_enable'),
        fontColor: $r('sys.color.ohos_id_color_emphasize'),
        action: () => {
          this.applySileoEnabled(true);
        }
      }
    });
  }

  private async applySileoEnabled(enabled: boolean): Promise<void> {
    try {
      this.jobCancelling = false;
      this.taskDockDismissed = false;
      setSileoEnabled(enabled);
      await this.refreshSnapshotNow();
      this.showToast(this.tr(enabled ? $r('app.string.toast_sileo_enabling') : $r('app.string.toast_sileo_disabling')));
    } catch (err) {
      this.showToast(this.tr($r('app.string.common_action_failed'), String(err)));
    }
  }

  private onRequestTweaksToggle(wantOn: boolean): void {
    const jb = this.snapshot?.jailbreak;
    const currentOn = jb?.tweaksEnabled ?? false;
    if (wantOn === currentOn) {
      return;
    }
    if (!this.snapshot || !this.snapshot.device.connected) {
      this.showToast(this.tr($r('app.string.toast_connect_hdc_first')));
      return;
    }
    if (this.snapshot.job.running) {
      this.showToast(this.tr($r('app.string.toast_job_busy')));
      return;
    }
    if (!wantOn) {
      this.applyTweaksEnabled(false);
      return;
    }
    this.getUIContext().showAlertDialog({
      title: $r('app.string.dialog_tweaks_title'),
      message: $r('app.string.dialog_tweaks_msg'),
      autoCancel: true,
      alignment: DialogAlignment.Center,
      primaryButton: {
        value: $r('app.string.common_cancel'),
        action: () => {}
      },
      secondaryButton: {
        value: $r('app.string.common_turn_on'),
        fontColor: $r('app.color.status_warning'),
        action: () => {
          this.applyTweaksEnabled(true);
        }
      }
    });
  }

  private async applyTweaksEnabled(enabled: boolean): Promise<void> {
    try {
      this.taskDockDismissed = false;
      setTweaksEnabled(enabled);
      await this.refreshSnapshotNow();
      this.showToast(this.tr(enabled ? $r('app.string.toast_tweaks_enabling') : $r('app.string.toast_tweaks_disabling')));
    } catch (err) {
      this.showToast(this.tr($r('app.string.common_action_failed'), String(err)));
    }
  }

  private async onToggleFeature(
    kind: 'wallpaper' | 'widgets' | 'assistive' | 'reduceTransparency',
    enabled: boolean
  ): Promise<void> {
    if (!this.snapshot || this.featuresSaving) {
      return;
    }
    const curWallpaper = this.snapshot.features?.wallpaperEnabled ?? false;
    const curWidgets = this.snapshot.features?.widgetsEnabled ?? false;
    const curAssistive = this.snapshot.features?.assistiveTouchEnabled ?? true;
    const curReduceTransparency = this.snapshot.features?.reduceTransparency ?? false;
    const curModel = this.snapshot.features?.deviceModel ?? DEFAULT_DEVICE_MODEL;
    const curScale = this.currentRenderScale();
    const nextWallpaper = kind === 'wallpaper' ? enabled : curWallpaper;
    const nextWidgets = kind === 'widgets' ? enabled : curWidgets;
    const nextAssistive = kind === 'assistive' ? enabled : curAssistive;
    const nextReduceTransparency = kind === 'reduceTransparency' ? enabled : curReduceTransparency;
    if (
      nextWallpaper === curWallpaper &&
      nextWidgets === curWidgets &&
      nextAssistive === curAssistive &&
      nextReduceTransparency === curReduceTransparency
    ) {
      return;
    }
    this.featuresSaving = true;
    try {
      await setFeatureFlags(
        nextWallpaper,
        nextWidgets,
        curModel,
        curScale,
        nextAssistive,
        nextReduceTransparency,
        this.isCustomResolutionEnabled(),
        this.customResolutionWidth(),
        this.customResolutionHeight()
      );
      await this.refreshSnapshotNow();
      this.showToast(this.tr($r('app.string.features_saved_toast')));
    } catch (err) {
      await this.refreshSnapshotNow();
      this.showToast(this.tr($r('app.string.features_save_failed'), String(err)));
    } finally {
      this.featuresSaving = false;
    }
  }

  private currentRenderScale(): number {
    if (this.isTvInstance()) return 1.0;
    const raw = this.snapshot?.features?.renderScale;
    if (raw === undefined || !Number.isFinite(raw) || raw <= 0) {
      return 0.67;
    }
    return raw;
  }

  private isRenderScaleSelected(target: number): boolean {
    return Math.abs(this.currentRenderScale() - target) < 0.05;
  }

  private isScalingEnabled(): boolean {
    return this.currentRenderScale() < 0.99;
  }

  private hostFollowRenderScale(): number {
    const preset = findDevicePreset(this.activeVmDeviceModel());
    const devW = Math.max(1, preset.width);
    const ratio = Math.max(0.5, Math.min(1.0, this.hostScreenW / devW));
    if (ratio >= 0.95) {
      return 1.0;
    }
    if (Math.abs(ratio - 0.67) < 0.05) {
      return 0.67;
    }
    if (ratio <= 0.54) {
      return 0.5;
    }
    return Math.round(ratio * 100) / 100;
  }

  private isCustomResolutionEnabled(): boolean {
    if (this.isTvInstance()) return false;
    return this.snapshot?.features?.customResolutionEnabled ?? false;
  }

  private customResolutionWidth(): number {
    const raw = this.snapshot?.features?.customWidth ?? 0;
    return Number.isFinite(raw) && raw > 0 ? Math.round(raw) : 0;
  }

  private customResolutionHeight(): number {
    const raw = this.snapshot?.features?.customHeight ?? 0;
    return Number.isFinite(raw) && raw > 0 ? Math.round(raw) : 0;
  }

  private syncCustomResolutionDraft(): void {
    const preset = findDevicePreset(this.activeVmDeviceModel());
    const cw = this.customResolutionWidth();
    const ch = this.customResolutionHeight();
    this.customResWidthText = String(cw > 0 ? cw : preset.width);
    this.customResHeightText = String(ch > 0 ? ch : preset.height);
  }

  private displaySettingsSummary(): string {
    if (this.isCustomResolutionEnabled()) {
      const cw = this.customResolutionWidth();
      const ch = this.customResolutionHeight();
      if (cw > 0 && ch > 0) {
        const label = `自定义 ${cw}×${ch}`;
        return this.snapshot?.features?.reduceTransparency ? `${label} · 降透` : label;
      }
    }
    const scale = this.currentRenderScale();
    let scaleLabel: string;
    if (scale >= 0.99) {
      scaleLabel = '原生';
    } else if (Math.abs(scale - 0.67) < 0.05) {
      scaleLabel = '缩放 2x';
    } else if (Math.abs(scale - 0.5) < 0.05) {
      scaleLabel = '省电 0.5x';
    } else {
      scaleLabel = `缩放 ${scale.toFixed(2)}x`;
    }
    if (this.snapshot?.features?.reduceTransparency) {
      return `${scaleLabel} · 降透`;
    }
    return scaleLabel;
  }

  private activeTargetResolutionSummary(): string {
    if (this.isCustomResolutionEnabled()) {
      const cw = this.customResolutionWidth();
      const ch = this.customResolutionHeight();
      if (cw > 0 && ch > 0) {
        return `${cw} × ${ch} px（自定义）`;
      }
    }
    const preset = findDevicePreset(this.activeVmDeviceModel());
    const scale = this.currentRenderScale();
    const outW = Math.round(preset.width * scale);
    const outH = Math.round(preset.height * scale);
    let tier = `自定义 ${scale.toFixed(2)}x`;
    if (scale >= 0.99) {
      tier = preset.ppi >= 400 ? '原生 @3x' : '原生 @2x';
    } else if (Math.abs(scale - 0.67) < 0.05) {
      tier = '标准 @2x';
    } else if (Math.abs(scale - 0.5) < 0.05) {
      tier = '省电 0.5x';
    }
    return `${outW} × ${outH} px（${tier}）`;
  }

  private openDisplaySettings(): void {
    this.captureHostScreenSize();
    const cur = this.currentRenderScale();
    if (cur < 0.99) {
      this.lastNonNativeScale = cur;
    }
    this.syncCustomResolutionDraft();
    this.navStack.pushPathByName('display', null);
  }

  private async saveCustomResolution(enabled: boolean, width: number, height: number): Promise<void> {
    if (!this.snapshot || this.featuresSaving) {
      return;
    }
    const curWallpaper = this.snapshot.features?.wallpaperEnabled ?? false;
    const curWidgets = this.snapshot.features?.widgetsEnabled ?? false;
    const curModel = this.snapshot.features?.deviceModel ?? DEFAULT_DEVICE_MODEL;
    const curScale = this.currentRenderScale();
    const curAssistive = this.snapshot.features?.assistiveTouchEnabled ?? true;
    const curReduceTransparency = this.snapshot.features?.reduceTransparency ?? false;
    this.featuresSaving = true;
    try {
      await setFeatureFlags(
        curWallpaper,
        curWidgets,
        curModel,
        curScale,
        curAssistive,
        curReduceTransparency,
        enabled,
        width,
        height
      );
      await this.refreshSnapshotNow();
      this.showToast(this.tr($r('app.string.features_saved_toast')));
    } catch (err) {
      await this.refreshSnapshotNow();
      this.showToast(this.tr($r('app.string.features_save_failed'), String(err)));
    } finally {
      this.featuresSaving = false;
    }
  }

  private onToggleCustomResolution(enabled: boolean): void {
    if (!this.snapshot || this.featuresSaving) {
      return;
    }
    if (enabled === this.isCustomResolutionEnabled()) {
      return;
    }
    if (enabled) {
      const preset = findDevicePreset(this.activeVmDeviceModel());
      this.customResWidthText = String(preset.width);
      this.customResHeightText = String(preset.height);
      this.saveCustomResolution(true, preset.width, preset.height);
    } else {
      const cw = this.customResolutionWidth();
      const ch = this.customResolutionHeight();
      this.saveCustomResolution(false, cw, ch);
    }
  }

  private onApplyCustomResolution(): void {
    if (!this.snapshot || this.featuresSaving) {
      return;
    }
    const w = Math.round(Number(this.customResWidthText.trim()));
    const h = Math.round(Number(this.customResHeightText.trim()));
    if (!Number.isFinite(w) || !Number.isFinite(h) || w < 320 || w > 4096 || h < 320 || h > 4096) {
      this.showToast(this.tr($r('app.string.features_custom_resolution_invalid')));
      return;
    }
    this.customResWidthText = String(w);
    this.customResHeightText = String(h);
    this.saveCustomResolution(true, w, h);
  }

  private onResetCustomResolutionToModel(): void {
    const preset = findDevicePreset(this.activeVmDeviceModel());
    this.customResWidthText = String(preset.width);
    this.customResHeightText = String(preset.height);
    this.saveCustomResolution(true, preset.width, preset.height);
  }

  private onToggleScalingEnabled(enabled: boolean): void {
    if (!this.snapshot || this.featuresSaving) {
      return;
    }
    if (enabled && !this.isScalingEnabled()) {
      const target = this.lastNonNativeScale < 0.99 ? this.lastNonNativeScale : 0.67;
      this.onSelectRenderScale(target);
    } else if (!enabled && this.isScalingEnabled()) {
      this.lastNonNativeScale = this.currentRenderScale();
      this.onSelectRenderScale(1.0);
    }
  }

  private renderScaleHint(scale: number): string {
    if (this.isCustomResolutionEnabled()) {
      return '已开启自定义分辨率，缩放比例暂不生效';
    }
    if (Math.abs(scale - 0.5) < 0.05) {
      return '宽高各 0.5×（约 1/4 像素，省电优先）· 重启模拟器后生效';
    }
    if (Math.abs(scale - 0.67) < 0.05) {
      return '宽高各 0.67×（标准 @2x，清晰流畅推荐）· 重启模拟器后生效';
    }
    if (scale >= 0.99) {
      return '原生 1.0× 分辨率（画质最高，GPU 负载最高）· 重启模拟器后生效';
    }
    return `宽高各 ${scale.toFixed(2)}× · 重启模拟器后生效`;
  }

  private async onSelectRenderScale(scale: number): Promise<void> {
    if (!this.snapshot || this.featuresSaving) {
      return;
    }
    if (this.isRenderScaleSelected(scale)) {
      return;
    }
    if (scale < 0.99) {
      this.lastNonNativeScale = scale;
    }
    const curWallpaper = this.snapshot.features?.wallpaperEnabled ?? false;
    const curWidgets = this.snapshot.features?.widgetsEnabled ?? false;
    const curModel = this.snapshot.features?.deviceModel ?? DEFAULT_DEVICE_MODEL;
    const curAssistive = this.snapshot.features?.assistiveTouchEnabled ?? true;
    const curReduceTransparency = this.snapshot.features?.reduceTransparency ?? false;
    this.featuresSaving = true;
    try {
      await setFeatureFlags(
        curWallpaper,
        curWidgets,
        curModel,
        scale,
        curAssistive,
        curReduceTransparency,
        this.isCustomResolutionEnabled(),
        this.customResolutionWidth(),
        this.customResolutionHeight()
      );
      await this.refreshSnapshotNow();
      this.showToast(this.tr($r('app.string.features_saved_toast')));
    } catch (err) {
      await this.refreshSnapshotNow();
      this.showToast(this.tr($r('app.string.features_save_failed'), String(err)));
    } finally {
      this.featuresSaving = false;
    }
  }

  private captureHostScreenSize(): void {
    try {
      const d = display.getDefaultDisplaySync();
      if (d && d.width > 0 && d.height > 0) {
        this.hostScreenW = Math.round(Math.min(d.width, d.height));
        this.hostScreenH = Math.round(Math.max(d.width, d.height));
      }
    } catch (_) {}
  }

  private openDevicePicker(): void {
    this.captureHostScreenSize();
    const vm = this.activeVm();
    if (isTvGuest(vm.osType)) return;
    this.deviceCategoryFilter = vm.osType === 'watch' ? 'watch' : (vm.osType === 'ipados' ? 'ipad' : 'iphone');
    this.navStack.pushPathByName('deviceModel', null);
  }

  private async onSelectDeviceModel(model: string): Promise<void> {
    if (this.featuresSaving) {
      return;
    }
    const vm = this.activeVm();
    this.navStack.pop();
    this.persistVmRegistry(updateVmDeviceModel(this.vmRegistry, vm.id, model));
    if (!this.snapshot) {
      this.showToast(this.tr($r('app.string.features_saved_toast')));
      return;
    }
    const curWallpaper = this.snapshot.features?.wallpaperEnabled ?? false;
    const curWidgets = this.snapshot.features?.widgetsEnabled ?? false;
    const curScale = this.currentRenderScale();
    this.featuresSaving = true;
    try {
      const curAssistive = this.snapshot.features?.assistiveTouchEnabled ?? true;
      const curReduceTransparency = this.snapshot.features?.reduceTransparency ?? false;
      await setFeatureFlags(
        curWallpaper,
        curWidgets,
        model,
        curScale,
        curAssistive,
        curReduceTransparency,
        this.isCustomResolutionEnabled(),
        this.customResolutionWidth(),
        this.customResolutionHeight()
      );
      await this.refreshSnapshotNow();
      this.showToast(this.tr($r('app.string.features_saved_toast')));
    } catch (err) {
      await this.refreshSnapshotNow();
      this.showToast(this.tr($r('app.string.features_save_failed'), String(err)));
    } finally {
      this.featuresSaving = false;
    }
  }

  private displayTagLabel(tag: 'island' | 'notch' | 'home' | 'pad' | 'watch' | 'duo' | 'tvos' | 'homeview'): Resource | string {
    if (tag === 'tvos') return 'Apple TV 4K（实验性）';
    if (tag === 'homeview') return 'Apple HomeView（实验性）';
    if (tag === 'duo') return '折叠双屏 · 灵动岛';
    if (tag === 'island') return $r('app.string.features_device_tag_island');
    if (tag === 'notch') return $r('app.string.features_device_tag_notch');
    if (tag === 'home') return $r('app.string.features_device_tag_home');
    if (tag === 'watch') return 'Apple Watch · 实验性';
    return $r('app.string.features_device_tag_pad');
  }

  private activeDeviceNativeResolutionLabel(): string {
    const preset = findDevicePreset(this.activeVmDeviceModel());
    return `${preset.name} (${preset.width} × ${preset.height}) · 本机 ${this.hostScreenW} × ${this.hostScreenH}`;
  }

  @Builder
  private displaySubpage() {
    NavDestination() {
      Column({ space: 0 }) {
        Row({ space: 8 }) {
          Button({ type: ButtonType.Circle, stateEffect: true }) {
            SymbolGlyph($r('sys.symbol.chevron_backward'))
              .fontSize(20)
              .fontColor([$r('app.color.text_primary')])
          }
          .width(38)
          .height(38)
          .backgroundColor($r('app.color.inset_background'))
          .onClick(() => {
            this.navStack.pop();
          })

          Text($r('app.string.features_display_sheet_title'))
            .fontSize(20)
            .fontWeight(FontWeight.Bold)
            .fontColor($r('app.color.text_primary'))
            .layoutWeight(1)
        }
        .width('100%')
        .height(56)
        .padding({ left: 16, right: 16 })
        .alignItems(VerticalAlign.Center)

        Scroll() {
          Column({ space: 12 }) {
          // 1 & 2. 启用缩放 + 缩放比例
          Column({ space: 12 }) {
            Row({ space: 12 }) {
              Column({ space: 3 }) {
                Text($r('app.string.features_display_scaling_title'))
                  .fontSize(15)
                  .fontWeight(FontWeight.Medium)
                  .fontColor($r('app.color.text_primary'))
                Text($r('app.string.features_display_scaling_desc'))
                  .fontSize(12)
                  .fontColor($r('app.color.text_secondary'))
                  .lineHeight(17)
              }
              .alignItems(HorizontalAlign.Start)
              .layoutWeight(1)

              Toggle({
                type: ToggleType.Switch,
                isOn: this.isScalingEnabled()
              })
                .selectedColor($r('sys.color.ohos_id_color_emphasize'))
                .enabled(!this.featuresSaving && !(this.snapshot?.job.running ?? false) && !this.isCustomResolutionEnabled())
                .onChange((isOn: boolean) => {
                  this.onToggleScalingEnabled(isOn);
                })
            }
            .width('100%')
            .alignItems(VerticalAlign.Center)

            Divider().color($r('app.color.border_subtle'))

            Column({ space: 8 }) {
              Text($r('app.string.features_display_scale_ratio_title'))
                .fontSize(14)
                .fontWeight(FontWeight.Medium)
                .fontColor($r('app.color.text_primary'))
                .width('100%')

              Row({ space: 8 }) {
                Button('省电 (0.5x)')
                  .layoutWeight(1)
                  .height(34)
                  .fontSize(12.5)
                  .fontWeight(this.isRenderScaleSelected(0.5) ? FontWeight.Bold : FontWeight.Normal)
                  .fontColor(this.isRenderScaleSelected(0.5) ? '#FFFFFF' : $r('app.color.text_primary'))
                  .backgroundColor(
                    this.isRenderScaleSelected(0.5)
                      ? $r('sys.color.ohos_id_color_emphasize')
                      : $r('app.color.inset_background')
                  )
                  .borderRadius(10)
                  .enabled(!this.featuresSaving && !(this.snapshot?.job.running ?? false) && !this.isCustomResolutionEnabled())
                  .onClick(() => {
                    this.onSelectRenderScale(0.5);
                  })

                Button('2x (推荐)')
                  .layoutWeight(1)
                  .height(34)
                  .fontSize(12.5)
                  .fontWeight(this.isRenderScaleSelected(0.67) ? FontWeight.Bold : FontWeight.Normal)
                  .fontColor(this.isRenderScaleSelected(0.67) ? '#FFFFFF' : $r('app.color.text_primary'))
                  .backgroundColor(
                    this.isRenderScaleSelected(0.67)
                      ? $r('sys.color.ohos_id_color_emphasize')
                      : $r('app.color.inset_background')
                  )
                  .borderRadius(10)
                  .enabled(!this.featuresSaving && !(this.snapshot?.job.running ?? false) && !this.isCustomResolutionEnabled())
                  .onClick(() => {
                    this.onSelectRenderScale(0.67);
                  })

                Button('原生 (1.0x)')
                  .layoutWeight(1)
                  .height(34)
                  .fontSize(12.5)
                  .fontWeight(this.isRenderScaleSelected(1.0) ? FontWeight.Bold : FontWeight.Normal)
                  .fontColor(this.isRenderScaleSelected(1.0) ? '#FFFFFF' : $r('app.color.text_primary'))
                  .backgroundColor(
                    this.isRenderScaleSelected(1.0)
                      ? $r('sys.color.ohos_id_color_emphasize')
                      : $r('app.color.inset_background')
                  )
                  .borderRadius(10)
                  .enabled(!this.featuresSaving && !(this.snapshot?.job.running ?? false) && !this.isCustomResolutionEnabled())
                  .onClick(() => {
                    this.onSelectRenderScale(1.0);
                  })
              }
              .width('100%')

              Row() {
                Text(this.renderScaleHint(this.currentRenderScale()))
                  .fontSize(12)
                  .fontColor($r('app.color.text_secondary'))
                  .layoutWeight(1)
                Text(this.activeTargetResolutionSummary())
                  .fontSize(12)
                  .fontWeight(FontWeight.Medium)
                  .fontColor($r('sys.color.ohos_id_color_emphasize'))
              }
              .width('100%')
            }
            .width('100%')
          }
          .width('100%')
          .padding(14)
          .borderRadius(16)
          .backgroundColor($r('app.color.card_background'))

          // 自定义分辨率
          Column({ space: 12 }) {
            Row({ space: 12 }) {
              Column({ space: 3 }) {
                Text($r('app.string.features_custom_resolution_title'))
                  .fontSize(15)
                  .fontWeight(FontWeight.Medium)
                  .fontColor($r('app.color.text_primary'))
                Text($r('app.string.features_custom_resolution_desc'))
                  .fontSize(12)
                  .fontColor($r('app.color.text_secondary'))
                  .lineHeight(17)
              }
              .alignItems(HorizontalAlign.Start)
              .layoutWeight(1)

              Toggle({
                type: ToggleType.Switch,
                isOn: this.isCustomResolutionEnabled()
              })
                .selectedColor($r('sys.color.ohos_id_color_emphasize'))
                .enabled(!this.featuresSaving && !(this.snapshot?.job.running ?? false) && !this.isTvInstance())
                .onChange((isOn: boolean) => {
                  this.onToggleCustomResolution(isOn);
                })
            }
            .width('100%')
            .alignItems(VerticalAlign.Center)

            if (this.isCustomResolutionEnabled()) {
              Divider().color($r('app.color.border_subtle'))

              Row({ space: 8 }) {
                Column({ space: 4 }) {
                  Text($r('app.string.features_custom_resolution_width'))
                    .fontSize(12)
                    .fontColor($r('app.color.text_secondary'))
                  TextInput({
                    text: this.customResWidthText,
                    placeholder: String(findDevicePreset(this.activeVmDeviceModel()).width)
                  })
                    .type(InputType.Number)
                    .height(38)
                    .fontSize(14)
                    .backgroundColor($r('app.color.inset_background'))
                    .borderRadius(10)
                    .enabled(!this.featuresSaving && !(this.snapshot?.job.running ?? false))
                    .onChange((val: string) => {
                      this.customResWidthText = val.replace(/[^0-9]/g, '');
                    })
                }
                .alignItems(HorizontalAlign.Start)
                .layoutWeight(1)

                Text('×')
                  .fontSize(16)
                  .fontWeight(FontWeight.Medium)
                  .fontColor($r('app.color.text_secondary'))
                  .margin({ top: 18 })

                Column({ space: 4 }) {
                  Text($r('app.string.features_custom_resolution_height'))
                    .fontSize(12)
                    .fontColor($r('app.color.text_secondary'))
                  TextInput({
                    text: this.customResHeightText,
                    placeholder: String(findDevicePreset(this.activeVmDeviceModel()).height)
                  })
                    .type(InputType.Number)
                    .height(38)
                    .fontSize(14)
                    .backgroundColor($r('app.color.inset_background'))
                    .borderRadius(10)
                    .enabled(!this.featuresSaving && !(this.snapshot?.job.running ?? false))
                    .onChange((val: string) => {
                      this.customResHeightText = val.replace(/[^0-9]/g, '');
                    })
                }
                .alignItems(HorizontalAlign.Start)
                .layoutWeight(1)
              }
              .width('100%')
              .alignItems(VerticalAlign.Center)

              Row({ space: 8 }) {
                Button($r('app.string.features_custom_resolution_reset'))
                  .layoutWeight(1)
                  .height(34)
                  .fontSize(12.5)
                  .fontColor($r('app.color.text_primary'))
                  .backgroundColor($r('app.color.inset_background'))
                  .borderRadius(10)
                  .enabled(!this.featuresSaving && !(this.snapshot?.job.running ?? false))
                  .onClick(() => {
                    this.onResetCustomResolutionToModel();
                  })

                Button($r('app.string.features_custom_resolution_apply'))
                  .layoutWeight(1)
                  .height(34)
                  .fontSize(12.5)
                  .fontWeight(FontWeight.Medium)
                  .fontColor('#FFFFFF')
                  .backgroundColor($r('sys.color.ohos_id_color_emphasize'))
                  .borderRadius(10)
                  .enabled(!this.featuresSaving && !(this.snapshot?.job.running ?? false))
                  .onClick(() => {
                    this.onApplyCustomResolution();
                  })
              }
              .width('100%')

              Text($r('app.string.features_custom_resolution_hint'))
                .fontSize(12)
                .fontColor($r('app.color.text_secondary'))
                .width('100%')
            }
          }
          .width('100%')
          .padding(14)
          .borderRadius(16)
          .backgroundColor($r('app.color.card_background'))

          // 3. 降低透明度（与 iOS com.apple.Accessibility.plist 双向同步）
          Row({ space: 12 }) {
            Column({ space: 3 }) {
              Text($r('app.string.features_reduce_transparency_title'))
                .fontSize(15)
                .fontWeight(FontWeight.Medium)
                .fontColor($r('app.color.text_primary'))
            }
            .alignItems(HorizontalAlign.Start)
            .layoutWeight(1)

            Toggle({
              type: ToggleType.Switch,
              isOn: this.snapshot?.features?.reduceTransparency ?? false
            })
              .selectedColor($r('sys.color.ohos_id_color_emphasize'))
              .enabled(!this.featuresSaving && !(this.snapshot?.job.running ?? false))
              .onChange((isOn: boolean) => {
                this.onToggleFeature('reduceTransparency', isOn);
              })
          }
          .width('100%')
          .padding(14)
          .borderRadius(16)
          .backgroundColor($r('app.color.card_background'))
          .alignItems(VerticalAlign.Center)
          }
          .width('100%')
          .constraintSize({ maxWidth: 960 })
          .padding({ left: 16, right: 16, top: 8, bottom: Math.max(32, this.safeBottom + 20) })
        }
        .layoutWeight(1)
        .width('100%')
        .scrollBar(BarState.Off)
        .align(Alignment.Top)
      }
      .width('100%')
      .height('100%')
      .padding({ top: Math.max(8, this.safeTop) })
      .backgroundColor($r('app.color.page_background'))
    }
    .hideTitleBar(true)
    .backgroundColor($r('app.color.page_background'))
  }

  @Builder
  private deviceModelSubpage() {
    NavDestination() {
      Column({ space: 0 }) {
        Row({ space: 8 }) {
          Button({ type: ButtonType.Circle, stateEffect: true }) {
            SymbolGlyph($r('sys.symbol.chevron_backward'))
              .fontSize(20)
              .fontColor([$r('app.color.text_primary')])
          }
          .width(38)
          .height(38)
          .backgroundColor($r('app.color.inset_background'))
          .onClick(() => {
            this.navStack.pop();
          })

          Text($r('app.string.features_device_picker_title'))
            .fontSize(20)
            .fontWeight(FontWeight.Bold)
            .fontColor($r('app.color.text_primary'))
            .layoutWeight(1)
        }
        .width('100%')
        .height(56)
        .padding({ left: 16, right: 16 })
        .alignItems(VerticalAlign.Center)

        Column({ space: 12 }) {

      Text(this.tr(
        $r('app.string.features_device_host_screen'),
        `${this.hostScreenW} × ${this.hostScreenH}`,
        formatAspectRatio(this.hostScreenW, this.hostScreenH)
      ))
        .fontSize(12.5)
        .fontColor($r('app.color.text_secondary'))
        .width('100%')

      if (this.activeVm().osType !== 'watch') {
        Row({ space: 8 }) {
          ForEach(['all', 'iphone', 'ipad'] as Array<'all' | DeviceCategory>, (cat: 'all' | DeviceCategory) => {
            Button(cat === 'all' ? $r('app.string.features_device_filter_all') : (cat === 'iphone' ? 'iPhone' : 'iPad'))
              .height(30)
              .fontSize(12.5)
              .fontWeight(this.deviceCategoryFilter === cat ? FontWeight.Medium : FontWeight.Normal)
              .borderRadius(15)
              .padding({ left: 14, right: 14 })
              .backgroundColor(this.deviceCategoryFilter === cat
                ? $r('sys.color.ohos_id_color_emphasize')
                : $r('app.color.inset_background'))
              .fontColor(this.deviceCategoryFilter === cat
                ? '#FFFFFF'
                : $r('app.color.text_primary'))
              .onClick(() => {
                this.deviceCategoryFilter = cat;
              })
          }, (cat: string) => cat)
        }
        .width('100%')
      }

      List({ space: 8 }) {
        ForEach(
          rankDevicesForHost(
            this.hostScreenW,
            this.hostScreenH,
            this.activeVm().osType === 'watch' ? 'watch' : this.deviceCategoryFilter
          ),
          (item: RankedDevicePreset) => {
            ListItem() {
              Row({ space: 12 }) {
                Column({ space: 3 }) {
                  Row({ space: 6 }) {
                    Text(item.preset.name)
                      .fontSize(15)
                      .fontWeight(FontWeight.Medium)
                      .fontColor($r('app.color.text_primary'))
                    if (item.recommended) {
                      Text($r('app.string.features_device_badge_recommended'))
                        .fontSize(10.5)
                        .fontWeight(FontWeight.Medium)
                        .fontColor('#FFFFFF')
                        .padding({ left: 6, right: 6, top: 2, bottom: 2 })
                        .borderRadius(6)
                        .backgroundColor($r('sys.color.ohos_id_color_emphasize'))
                    }
                  }
                  Text(`${item.preset.width}×${item.preset.height} · ${item.aspectLabel} · ${item.preset.model}`)
                    .fontSize(12)
                    .fontFamily('monospace')
                    .fontColor($r('app.color.text_secondary'))
                    .maxLines(1)
                    .textOverflow({ overflow: TextOverflow.Ellipsis })
                  Text(this.displayTagLabel(item.preset.displayTag))
                    .fontSize(11)
                    .fontColor($r('app.color.text_secondary'))
                }
                .alignItems(HorizontalAlign.Start)
                .layoutWeight(1)

                if ((this.snapshot?.features?.deviceModel || DEFAULT_DEVICE_MODEL) === item.preset.model) {
                  SymbolGlyph($r('sys.symbol.checkmark_circle_fill'))
                    .fontSize(22)
                    .fontColor([$r('sys.color.ohos_id_color_emphasize')])
                }
              }
              .width('100%')
              .padding({ left: 14, right: 14, top: 11, bottom: 11 })
              .backgroundColor($r('app.color.card_background'))
              .borderRadius(14)
              .onClick(() => {
                this.onSelectDeviceModel(item.preset.model);
              })
            }
          },
          (item: RankedDevicePreset) => `${item.preset.model}-${this.deviceCategoryFilter}`
        )
      }
      .layoutWeight(1)
      .width('100%')
      .scrollBar(BarState.Off)
      .contentEndOffset(Math.max(24, this.safeBottom + 16))
        }
        .layoutWeight(1)
        .width('100%')
        .constraintSize({ maxWidth: 960 })
        .padding({ left: 16, right: 16, top: 8, bottom: 0 })
      }
      .width('100%')
      .height('100%')
      .padding({ top: Math.max(8, this.safeTop) })
      .backgroundColor($r('app.color.page_background'))
    }
    .hideTitleBar(true)
    .backgroundColor($r('app.color.page_background'))
  }

  private async onPickLocalSileoDeb(): Promise<void> {
    if (!this.snapshot || this.snapshot.job.running) {
      return;
    }
    try {
      const context = this.getUIContext().getHostContext() as common.UIAbilityContext;
      const options = new picker.DocumentSelectOptions();
      options.fileSuffixFilters = [this.tr($r('app.string.picker_filter_sileo_deb'))];
      options.maxSelectNumber = 1;
      const uris = await new picker.DocumentViewPicker(context).select(options);
      if (uris.length === 0) {
        return;
      }
      const workDir = `${context.getApplicationContext().filesDir}/work`;
      if (!fs.accessSync(workDir)) {
        fs.mkdirSync(workDir, true);
      }
      const localDeb = `${workDir}/sileo_picked_${Date.now()}.deb`;
      const src = fs.openSync(uris[0], fs.OpenMode.READ_ONLY);
      try {
        await fs.copyFile(src.fd, localDeb);
      } finally {
        fs.closeSync(src);
      }
      this.jobCancelling = false;
      this.taskDockDismissed = false;
      importSileoDeb(localDeb);
      await this.refreshSnapshotNow();
      this.showToast(this.tr($r('app.string.toast_sileo_deb_importing')));
    } catch (err) {
      this.showToast(this.tr($r('app.string.toast_sileo_deb_pick_failed'), String(err)));
    }
  }

  private findSileoApp(): InstalledGuestItem | undefined {
    return this.userApps.find((a: InstalledGuestItem) => a.bundleId === 'org.coolstar.SileoStore');
  }

  private hasActiveInstallQueue(): boolean {
    return this.installQueue.some((item: QueuedInstallItem) =>
      item.status === 'pending' || item.status === 'copying' || item.status === 'installing');
  }

  private hasPendingInstallQueue(): boolean {
    return this.installQueue.some((item: QueuedInstallItem) => item.status === 'pending');
  }

  private isNonIpaJobRunning(): boolean {
    return this.snapshot !== undefined && this.snapshot.job.running && this.snapshot.job.kind !== 'install-ipa';
  }

  private extractDisplayName(uri: string): string {
    const slash = uri.lastIndexOf('/');
    const rawName = slash >= 0 ? uri.substring(slash + 1) : uri;
    try {
      return decodeURIComponent(rawName);
    } catch (_) {
      return rawName;
    }
  }

  private updateQueueItem(
    id: number,
    status: QueueItemStatus,
    error: string = '',
    localPath?: string
  ): void {
    this.installQueue = this.installQueue.map((item: QueuedInstallItem): QueuedInstallItem => {
      if (item.id !== id) {
        return item;
      }
      return {
        id: item.id,
        name: item.name,
        sourceUri: item.sourceUri,
        localPath: localPath !== undefined ? localPath : item.localPath,
        status,
        error
      };
    });
  }

  private cleanupLocalPkg(path: string): void {
    if (!path || path.length === 0) {
      return;
    }
    try {
      if (fs.accessSync(path)) {
        if (fs.statSync(path).isDirectory()) {
          fs.rmdirSync(path);
        } else {
          fs.unlinkSync(path);
        }
      }
    } catch (_) {}
  }

  private onActiveQueueItemFinished(ok: boolean, error: string): void {
    const finishedId = this.activeQueueItemId;
    const finishedItem = this.installQueue.find((item: QueuedInstallItem) => item.id === finishedId);
    this.activeQueueItemId = 0;
    this.activeQueueJobSubmitted = false;
    if (finishedItem) {
      this.cleanupLocalPkg(finishedItem.localPath);
      this.updateQueueItem(finishedId, ok ? 'done' : 'failed', ok ? '' : (error || this.tr($r('app.string.queue_status_failed'))), '');
    }
    setTimeout(() => {
      this.advanceInstallQueue();
    }, 0);
  }

  private onRemoveQueuedItem(id: number): void {
    this.installQueue = this.installQueue.filter((item: QueuedInstallItem) =>
      !(item.id === id && item.status === 'pending'));
  }

  private onClearInstallQueue(): void {
    if (this.hasActiveInstallQueue()) {
      this.installQueue = this.installQueue.filter((item: QueuedInstallItem) => item.status !== 'pending');
    } else {
      this.installQueue = [];
    }
  }

  private async advanceInstallQueue(): Promise<void> {
    if (this.queueAdvancing || this.activeQueueItemId > 0) {
      return;
    }
    if (this.snapshot?.job.running) {
      return;
    }
    const nextItem = this.installQueue.find((item: QueuedInstallItem) => item.status === 'pending');
    if (!nextItem) {
      if (this.installQueue.length > 1) {
        const doneCount = this.installQueue.filter((item: QueuedInstallItem) => item.status === 'done').length;
        const failCount = this.installQueue.filter((item: QueuedInstallItem) => item.status === 'failed').length;
        if (failCount === 0) {
          this.showToast(this.tr($r('app.string.toast_queue_all_done'), doneCount));
        } else {
          this.showToast(this.tr($r('app.string.toast_queue_partial_done'), doneCount, failCount));
        }
      }
      return;
    }

    this.queueAdvancing = true;
    this.activeQueueItemId = nextItem.id;
    let localPkg = '';
    try {
      this.updateQueueItem(nextItem.id, 'copying');
      const context = this.getUIContext().getHostContext() as common.UIAbilityContext;
      const workDir = `${context.getApplicationContext().filesDir}/work`;
      if (!fs.accessSync(workDir)) {
        fs.mkdirSync(workDir, true);
      }
      const lowerUri = decodeURIComponent(nextItem.sourceUri).toLowerCase();
      let ext = '.ipa';
      if (lowerUri.endsWith('.deb')) {
        ext = '.deb';
      } else if (lowerUri.endsWith('.tipa')) {
        ext = '.tipa';
      } else if (lowerUri.endsWith('.app')) {
        ext = '.app';
      }
      localPkg = `${workDir}/queue_${nextItem.id}${ext}`;
      const src = fs.openSync(nextItem.sourceUri, fs.OpenMode.READ_ONLY);
      try {
        await fs.copyFile(src.fd, localPkg);
      } finally {
        fs.closeSync(src);
      }
      this.updateQueueItem(nextItem.id, 'installing', '', localPkg);
      this.taskDockDismissed = false;
      startInstallIpa(localPkg, false);
      this.activeQueueJobSubmitted = true;
      this.queueAdvancing = false;
      await this.refreshSnapshotNow();
    } catch (err) {
      this.cleanupLocalPkg(localPkg);
      this.activeQueueItemId = 0;
      this.activeQueueJobSubmitted = false;
      this.queueAdvancing = false;
      this.updateQueueItem(nextItem.id, 'failed', String(err), '');
      setTimeout(() => {
        this.advanceInstallQueue();
      }, 0);
    }
  }

  private async onPickAndInstallIpa(): Promise<void> {
    try {
      const context = this.getUIContext().getHostContext() as common.UIAbilityContext;
      const options = new picker.DocumentSelectOptions();
      options.fileSuffixFilters = [this.tr($r('app.string.picker_filter_ios_pkg'))];
      options.maxSelectNumber = 50;
      const uris = await new picker.DocumentViewPicker(context).select(options);
      if (uris.length === 0) {
        return;
      }
      const baseQueue: QueuedInstallItem[] = this.hasActiveInstallQueue() ? this.installQueue.slice() : [];
      for (const uri of uris) {
        this.nextQueueId += 1;
        baseQueue.push({
          id: this.nextQueueId,
          name: this.extractDisplayName(uri),
          sourceUri: uri,
          localPath: '',
          status: 'pending',
          error: ''
        });
      }
      this.installQueue = baseQueue;
      this.taskDockDismissed = false;
      if (uris.length > 1) {
        this.showToast(this.tr($r('app.string.toast_queue_added_many'), uris.length));
      } else if (this.activeQueueItemId > 0 || this.snapshot?.job.running) {
        this.showToast(this.tr($r('app.string.toast_queue_added_one')));
      }
      await this.advanceInstallQueue();
    } catch (err) {
      this.showToast(this.tr($r('app.string.toast_queue_pick_failed'), String(err)));
    }
  }

  private async onLaunchGuest(app: InstalledGuestItem): Promise<void> {
    try {
      await launchApp(app.moduleName, app.abilityName, app.bundleId);
    } catch (err) {
      this.showToast(this.tr($r('app.string.toast_launch_failed'), String(err)));
    }
  }

  private onConfirmUninstallGuest(app: InstalledGuestItem): void {
    if (!this.isAppRemovable(app)) {
      this.showToast(this.tr($r('app.string.toast_system_app_not_removable')));
      return;
    }
    this.getUIContext().showAlertDialog({
      title: this.tr($r('app.string.dialog_uninstall_title'), app.name),
      message: this.tr($r('app.string.dialog_uninstall_msg'), app.name, app.bundleId),
      autoCancel: true,
      alignment: DialogAlignment.Center,
      primaryButton: {
        value: $r('app.string.common_cancel'),
        action: () => {}
      },
      secondaryButton: {
        value: $r('app.string.common_uninstall'),
        fontColor: $r('app.color.status_danger'),
        action: () => {
          this.performUninstallGuest(app);
        }
      }
    });
  }

  private async performUninstallGuest(app: InstalledGuestItem): Promise<void> {
    try {
      await uninstallApp(app.moduleName, app.bundleId, app.containerUuid ?? '');
      await this.refreshSnapshotNow();
      this.showToast(this.tr($r('app.string.toast_uninstall_done'), app.name));
    } catch (err) {
      this.showToast(this.tr($r('app.string.toast_uninstall_failed'), String(err)));
    }
  }

  private async onOpenHarmonios(): Promise<void> {
    if (this.launchingSimulator) {
      return;
    }
    if (!this.snapshot || !this.snapshot.device.connected) {
      this.activeTab = 2;
      this.showToast(this.tr($r('app.string.toast_connect_hdc_first')));
      return;
    }
    const vm = this.activeVm();
    if (!this.isActiveVmInstalled()) {
      this.onInstallImageForVm(vm);
      return;
    }
    this.launchingSimulator = true;
    try {
      const targetRoot = resolveVmRootDir(vm);
      await setActiveVmContext(targetRoot, vm.osType);
      const targetModel = vm.deviceModel || DEFAULT_DEVICE_MODEL;
      const curModel = this.snapshot?.features?.deviceModel || '';
      if (targetModel.length > 0 && (isTvGuest(vm.osType) || targetModel !== curModel)) {
        const curWallpaper = vm.osType === 'watch' || isTvGuest(vm.osType) ? false : (this.snapshot.features?.wallpaperEnabled ?? false);
        const curWidgets = vm.osType === 'watch' || isTvGuest(vm.osType) ? false : (this.snapshot.features?.widgetsEnabled ?? false);
        const curAssistive = this.snapshot.features?.assistiveTouchEnabled ?? true;
        const curReduceTransparency = this.snapshot.features?.reduceTransparency ?? false;
        await setFeatureFlags(
          curWallpaper,
          curWidgets,
          targetModel,
          this.currentRenderScale(),
          curAssistive,
          curReduceTransparency,
          this.isCustomResolutionEnabled(),
          this.customResolutionWidth(),
          this.customResolutionHeight()
        );
      }
      await launchApp('harmonios', 'HarmoniosAbility');
    } catch (err) {
      this.showToast(this.tr($r('app.string.toast_launch_harmonios_failed'), String(err)));
    } finally {
      this.launchingSimulator = false;
    }
  }

  private shortcutIdFor(app: InstalledGuestItem): string {
    const key = app.bundleId || app.moduleName;
    let hash = 2166136261;
    for (let i = 0; i < key.length; ++i) {
      hash = Math.imul(hash ^ key.charCodeAt(i), 16777619);
    }
    return `guest_${(hash >>> 0).toString(16)}`;
  }

  private async resolveShortcutIcon(app: InstalledGuestItem, context: common.UIAbilityContext): Promise<string> {
    const directory = `${context.filesDir}/shortcut-icons`;
    const fallbackPath = `${directory}/default.png`;
    try {
      if (app.iconPath && app.iconPath.length > 0) {
        const lowerPath = app.iconPath.toLowerCase();
        const supported = lowerPath.endsWith('.png') || lowerPath.endsWith('.webp');
        if (supported && fs.accessSync(app.iconPath) && fs.statSync(app.iconPath).size <= 100 * 1024) {
          return app.iconPath;
        }
      }
      if (!fs.accessSync(directory)) {
        fs.mkdirSync(directory, true);
      }
      if (!fs.accessSync(fallbackPath)) {
        const bytes = await context.resourceManager.getMediaContent($r('app.media.startIcon').id);
        const file = fs.openSync(fallbackPath, fs.OpenMode.CREATE | fs.OpenMode.READ_WRITE | fs.OpenMode.TRUNC);
        try {
          fs.writeSync(file.fd, bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength));
        } finally {
          fs.closeSync(file);
        }
      }
    } catch (_) {}
    return fallbackPath;
  }

  private shortcutErrorMessage(appName: string, code: number): string {
    if (code === 1006620003) {
      return this.tr($r('app.string.toast_shortcut_already_exists'), appName);
    }
    if (code === 1006620004) {
      return this.tr($r('app.string.toast_shortcut_limit_reached'));
    }
    if (code === 1006620007) {
      return this.tr($r('app.string.toast_shortcut_cancelled'));
    }
    return this.tr($r('app.string.toast_shortcut_failed'), appName, code);
  }

  private appKey(app: InstalledGuestItem): string {
    return `${app.category ?? 'user'}:${app.bundleId || app.moduleName}:${app.containerUuid ?? ''}`;
  }

  private async addAppToHomeScreen(app: InstalledGuestItem): Promise<void> {
    if (this.shortcutBusyId.length > 0) {
      return;
    }
    this.shortcutBusyId = this.appKey(app);
    try {
      const context = this.getUIContext().getHostContext() as common.UIAbilityContext;
      const iconPath = await this.resolveShortcutIcon(app, context);
      const shortcutId = this.shortcutIdFor(app);
      const targetBundle = this.snapshot?.targetBundle || 'fun.oboard.harmonios';
      const launchModule = 'harmonios';
      const launchAbility = 'HarmoniosAbility';
      const directWant: Want = {
        bundleName: targetBundle,
        moduleName: launchModule,
        abilityName: launchAbility,
        parameters: {
          'bundleId': app.bundleId,
          'targetBundleId': app.bundleId,
          'appName': app.name
        }
      };
      const trampolineWant: Want = {
        bundleName: context.abilityInfo.bundleName,
        moduleName: 'entry',
        abilityName: 'InstallerAbility',
        parameters: {
          'shortcutLaunch': true,
          'targetBundle': targetBundle,
          'launchModule': launchModule,
          'launchAbility': launchAbility,
          'bundleId': app.bundleId,
          'appName': app.name
        }
      };

      let tid: string = '';
      let lastCode: number = -1;
      try {
        const directRes = await productViewManager.checkPinShortcutPermitted(
          context, shortcutId, directWant, app.name, iconPath, '');
        lastCode = directRes.code;
        if (directRes.code === 0 && directRes.tid) {
          tid = directRes.tid;
        }
      } catch (directErr) {
        const derr = directErr as BusinessError;
        lastCode = derr.code || -1;
      }

      if (!tid && lastCode !== 1006620003 && lastCode !== 1006620004 && lastCode !== 1006620007) {
        const fallbackRes = await productViewManager.checkPinShortcutPermitted(
          context, shortcutId, trampolineWant, app.name, iconPath, '');
        lastCode = fallbackRes.code;
        if (fallbackRes.code === 0 && fallbackRes.tid) {
          tid = fallbackRes.tid;
        }
      }

      if (!tid) {
        this.showToast(this.shortcutErrorMessage(app.name, lastCode));
        return;
      }

      await productViewManager.requestNewPinShortcut(context, tid);
      this.showToast(this.tr($r('app.string.toast_shortcut_added'), app.name));
    } catch (error) {
      const err = error as BusinessError;
      const code = err.code || -1;
      this.showToast(this.shortcutErrorMessage(app.name, code));
    } finally {
      this.shortcutBusyId = '';
    }
  }

  private onCommitRenameVm(vm: VmInstance): void {
    const trimmed = this.renamingVmDraft.trim();
    if (!trimmed) {
      this.showToast('设备名称不能为空');
      return;
    }
    const updated = renameVmInstance(this.vmRegistry, vm.id, trimmed);
    if (updated) {
      this.persistVmRegistry(updated);
      this.showToast(`已重命名为「${trimmed}」`);
    }
    this.renamingVmId = '';
    this.renamingVmDraft = '';
  }

  private async addVmToHomeScreen(vm: VmInstance): Promise<void> {
    if (this.shortcutBusyId.length > 0) {
      return;
    }
    this.shortcutBusyId = `vm:${vm.id}`;
    try {
      const context = this.getUIContext().getHostContext() as common.UIAbilityContext;
      const iconPath = await this.resolveShortcutIcon({
        moduleName: '',
        abilityName: '',
        bundleId: '',
        name: vm.name,
        version: vm.ipswVersion,
        iconPath: '',
        category: 'system',
        removable: false,
        containerUuid: ''
      }, context);
      const shortcutId = `vm_${vm.id}`.replace(/[^a-zA-Z0-9_]/g, '_').slice(0, 48);
      const trampolineWant: Want = {
        bundleName: context.abilityInfo.bundleName,
        moduleName: 'entry',
        abilityName: 'InstallerAbility',
        parameters: {
          'shortcutLaunch': true,
          'vmShortcut': true,
          'vmId': vm.id,
          'vmName': vm.name,
          'vmOsType': vm.osType,
          'vmRootDir': resolveVmRootDir(vm)
        }
      };
      const res = await productViewManager.checkPinShortcutPermitted(
        context, shortcutId, trampolineWant, vm.name, iconPath, '');
      if (res.code !== 0 || !res.tid) {
        this.showToast(this.shortcutErrorMessage(vm.name, res.code || -1));
        return;
      }
      await productViewManager.requestNewPinShortcut(context, res.tid);
      this.showToast(`已将「${vm.name}」添加到桌面`);
    } catch (error) {
      const err = error as BusinessError;
      this.showToast(this.shortcutErrorMessage(vm.name, err.code || -1));
    } finally {
      this.shortcutBusyId = '';
    }
  }

  private async onExportAndShareLogs(): Promise<void> {
    if (this.exportingLogs) {
      return;
    }
    this.exportingLogs = true;
    try {
      const context = this.getUIContext().getHostContext() as common.UIAbilityContext | undefined;
      if (!context) {
        this.showToast(this.tr($r('app.string.toast_context_unavailable')));
        return;
      }
      const outDir = `${context.cacheDir}/exported-logs`;
      const snapDev = this.snapshot?.device;
      if (snapDev && !snapDev.connected && snapDev.addr && snapDev.addr.length > 0 && !this.connecting) {
        this.showToast(this.tr($r('app.string.toast_log_reconnecting')));
        this.connecting = true;
        try {
          await connectHdc(snapDev.addr);
          await this.refreshSnapshotNow();
        } catch (_) {
        } finally {
          this.connecting = false;
        }
      }
      this.showToast(this.tr($r('app.string.toast_log_collecting')));
      const info = await exportRecentLogs(outDir);
      if (!info.hdcConnected) {
        await this.refreshSnapshotNow();
        this.showToast(this.tr($r('app.string.toast_log_local_only')));
      }

      const logUtd = utd.getUniformDataTypeByFilenameExtension('.log', utd.UniformDataType.PLAIN_TEXT)
        || utd.UniformDataType.PLAIN_TEXT;
      const uri = fileUri.getUriFromPath(info.path);
      const sizeStr = this.fmtBytes(info.sizeBytes);
      const desc = info.hdcConnected
        ? this.tr($r('app.string.log_desc_connected'), info.lineCount, sizeStr)
        : this.tr($r('app.string.log_desc_local'), info.lineCount, sizeStr);

      try {
        const shareData = new systemShare.SharedData({
          utd: logUtd,
          uri: uri,
          title: info.fileName,
          description: desc,
          label: 'FILE'
        });
        const controller = new systemShare.ShareController(shareData);
        await controller.show(context, {
          selectionMode: systemShare.SelectionMode.SINGLE,
          previewMode: systemShare.SharePreviewMode.DETAIL
        });
      } catch (_) {
        const savePicker = new picker.DocumentViewPicker(context);
        const saveOpts = new picker.DocumentSaveOptions();
        saveOpts.newFileNames = [info.fileName];
        const savedUris = await savePicker.save(saveOpts);
        if (savedUris && savedUris.length > 0) {
          const srcFile = fs.openSync(info.path, fs.OpenMode.READ_ONLY);
          const dstFile = fs.openSync(savedUris[0], fs.OpenMode.CREATE | fs.OpenMode.READ_WRITE | fs.OpenMode.TRUNC);
          try {
            const st = fs.statSync(srcFile.fd);
            const buf = new ArrayBuffer(st.size);
            fs.readSync(srcFile.fd, buf);
            fs.writeSync(dstFile.fd, buf);
          } finally {
            fs.closeSync(srcFile);
            fs.closeSync(dstFile);
          }
          this.showToast(this.tr($r('app.string.toast_log_saved'), info.fileName));
        }
      }
    } catch (err) {
      const msg = (err as Error)?.message || String(err);
      this.showToast(this.tr($r('app.string.toast_log_export_failed'), msg));
    } finally {
      this.exportingLogs = false;
    }
  }

  private isSystemApp(app: InstalledGuestItem): boolean {
    if (app.category === 'system') {
      return true;
    }
    if (app.category === 'user') {
      return false;
    }
    const bid = (app.bundleId || '').toLowerCase();
    return bid.startsWith('com.apple.') || bid === 'fun.oboard.harmonios.home';
  }

  private isAppRemovable(app: InstalledGuestItem): boolean {
    if (app.removable !== undefined) {
      return app.removable;
    }
    return !this.isSystemApp(app);
  }

  private syncAppLists(snap: InstallerSnapshot): void {
    const users: InstalledGuestItem[] = [];
    const sys: InstalledGuestItem[] = [];
    for (const app of snap.device.installedApps) {
      if (this.isSystemApp(app)) {
        sys.push(app);
      } else {
        users.push(app);
      }
    }
    users.sort((a: InstalledGuestItem, b: InstalledGuestItem) => a.name.localeCompare(b.name));
    sys.sort((a: InstalledGuestItem, b: InstalledGuestItem) => a.name.localeCompare(b.name));
    this.userApps = users;
    this.systemApps = sys;
  }

  private filteredApps(list: InstalledGuestItem[]): InstalledGuestItem[] {
    const q = this.appSearchQuery.trim().toLowerCase();
    if (q.length === 0) {
      return list;
    }
    return list.filter((a: InstalledGuestItem) =>
      a.name.toLowerCase().includes(q) || a.bundleId.toLowerCase().includes(q));
  }

  private appInitial(name: string): string {
    const trimmed = (name || '').trim();
    return trimmed.length > 0 ? trimmed.substring(0, 1).toUpperCase() : '?';
  }

  private queueStatusLabel(item: QueuedInstallItem): string {
    if (item.status === 'copying') return this.tr($r('app.string.queue_status_copying'));
    if (item.status === 'installing') return this.tr($r('app.string.queue_status_installing'));
    if (item.status === 'done') return this.tr($r('app.string.common_done'));
    if (item.status === 'failed') {
      return item.error.length > 0
        ? this.tr($r('app.string.queue_status_failed_detail'), item.error)
        : this.tr($r('app.string.queue_status_failed'));
    }
    return this.tr($r('app.string.queue_status_pending'));
  }

  private queueDoneCount(): number {
    return this.installQueue.filter((item: QueuedInstallItem) =>
      item.status === 'done' || item.status === 'failed').length;
  }

  private currentJobTitle(): string {
    if (!this.snapshot) {
      return this.tr($r('app.string.common_processing'));
    }
    const job = this.snapshot.job;
    if (this.jobCancelling) {
      return this.tr($r('app.string.common_cancelling'));
    }
    if (!job.running) {
      if (job.cancelled) return this.tr($r('app.string.common_cancelled'));
      return job.ok ? this.tr($r('app.string.common_done')) : this.tr($r('app.string.common_failed'));
    }
    switch (job.kind) {
      case 'huawei-sign': return this.tr($r('app.string.job_title_huawei_sign'));
      case 'ipsw-env': return this.tr($r('app.string.job_title_ipsw_env'));
      case 'update-app': return this.tr($r('app.string.job_title_update_app'));
      case 'update-runtime': return this.tr($r('app.string.job_title_update_runtime'));
      case 'update-ioscache': return this.tr($r('app.string.job_title_update_ioscache'));
      case 'update-iossystm': return this.tr($r('app.string.job_title_update_iossystm'));
      case 'update-sysapps': return this.tr($r('app.string.job_title_update_sysapps'));
      case 'update-fonts': return this.tr($r('app.string.job_title_update_fonts'));
      case 'update-rootfs': return this.tr($r('app.string.job_title_update_rootfs'));
      case 'install-ipa': return this.tr($r('app.string.job_title_install_ipa'));
      case 'jailbreak-sileo': return this.tr($r('app.string.job_title_jb_sileo'));
      case 'jailbreak-tweaks': return this.tr($r('app.string.job_title_jb_tweaks'));
      case 'factory-reset': return this.tr($r('app.string.job_title_factory_reset'));
      default: return this.tr($r('app.string.common_processing'));
    }
  }

  private shouldShowTaskDock(): boolean {
    if (this.hasActiveInstallQueue()) {
      return true;
    }
    if (!this.snapshot) {
      return false;
    }
    const job = this.snapshot.job;
    if (job.running) {
      return true;
    }
    if (job.done && !job.ok && !job.cancelled && !this.taskDockDismissed) {
      return true;
    }
    return false;
  }

  // =========================================================================
  // Shared Builders & Sheets
  // =========================================================================

  @Builder
  private appActionMenu(app: InstalledGuestItem) {
    Menu() {
      MenuItem({
        symbolStartIcon: new SymbolGlyphModifier($r('sys.symbol.play_circle'))
          .fontSize(18)
          .fontColor([$r('app.color.text_primary')]),
        content: $r('app.string.common_open')
      })
        .onClick(() => this.onLaunchGuest(app))

      MenuItem({
        symbolStartIcon: new SymbolGlyphModifier($r('sys.symbol.house'))
          .fontSize(18)
          .fontColor([$r('app.color.text_primary')]),
        content: $r('app.string.menu_add_to_home')
      })
        .enabled(this.shortcutBusyId.length === 0)
        .onClick(() => this.addAppToHomeScreen(app))

      if (this.isAppRemovable(app)) {
        MenuItem({
          symbolStartIcon: new SymbolGlyphModifier($r('sys.symbol.trash'))
            .fontSize(18)
            .fontColor([$r('app.color.status_danger')]),
          content: $r('app.string.common_uninstall')
        })
          .contentFontColor($r('app.color.status_danger'))
          .onClick(() => this.onConfirmUninstallGuest(app))
      }
    }
  }

  @Builder
  private installedAppRow(app: InstalledGuestItem) {
    Row({ space: 10 }) {
      Row({ space: 12 }) {
        if (app.iconPath && app.iconPath.length > 0) {
          Image(`file://${app.iconPath}`)
            .width(42)
            .height(42)
            .borderRadius(11)
            .objectFit(ImageFit.Cover)
            .backgroundColor($r('app.color.inset_background'))
        } else {
          Column() {
            Text(this.appInitial(app.name))
              .fontSize(17)
              .fontWeight(FontWeight.Bold)
              .fontColor($r('sys.color.ohos_id_color_emphasize'))
          }
          .width(42)
          .height(42)
          .borderRadius(11)
          .justifyContent(FlexAlign.Center)
          .alignItems(HorizontalAlign.Center)
          .backgroundColor($r('app.color.inset_background'))
        }

        Column({ space: 2 }) {
          Text(app.name)
            .fontSize(15)
            .fontWeight(FontWeight.Medium)
            .fontColor($r('app.color.text_primary'))
            .maxLines(1)
            .textOverflow({ overflow: TextOverflow.Ellipsis })
          Text(`${app.version} · ${app.bundleId}`)
            .fontSize(11.5)
            .fontColor($r('app.color.text_secondary'))
            .maxLines(1)
            .wordBreak(WordBreak.BREAK_ALL)
            .textOverflow({ overflow: TextOverflow.Ellipsis })
        }
        .alignItems(HorizontalAlign.Start)
        .layoutWeight(1)
      }
      .layoutWeight(1)
      .alignItems(VerticalAlign.Center)
      .onClick(() => this.onLaunchGuest(app))

      Button({ type: ButtonType.Circle, stateEffect: true }) {
        if (this.shortcutBusyId.length > 0 && this.shortcutBusyId === this.appKey(app)) {
          LoadingProgress()
            .width(16)
            .height(16)
            .color($r('sys.color.ohos_id_color_emphasize'))
        } else {
          SymbolGlyph($r('sys.symbol.dot_grid_1x2'))
            .fontSize(18)
            .fontColor([$r('app.color.text_secondary')])
        }
      }
        .width(34)
        .height(34)
        .backgroundColor($r('app.color.inset_background'))
        .accessibilityText(this.tr($r('app.string.a11y_more_actions'), app.name))
        .bindMenu(this.appActionMenu(app))
    }
    .width('100%')
    .alignItems(VerticalAlign.Center)
    .padding({ top: 10, bottom: 10 })
  }

  @Builder
  private huaweiAuthSheet() {
    Column({ space: 12 }) {
      Row() {
        Text($r('app.string.sheet_huawei_auth_title'))
          .fontSize(18)
          .fontWeight(FontWeight.Bold)
          .fontColor($r('app.color.text_primary'))
        Blank()
        Button($r('app.string.common_cancel'))
          .fontSize(13)
          .backgroundColor($r('app.color.inset_background'))
          .fontColor($r('app.color.text_primary'))
          .onClick(() => {
            cancelHuaweiSign();
            this.authSheetVisible = false;
            this.authUrl = '';
          })
      }
      .width('100%')
      .padding({ left: 16, right: 16, top: 12 })

      if (this.authUrl.length > 0) {
        Web({ src: this.authUrl, controller: this.webController })
          .javaScriptAccess(true)
          .domStorageAccess(true)
          .darkMode(WebDarkMode.Auto)
          .width('100%')
          .layoutWeight(1)
      }
    }
    .width('100%')
    .height('100%')
  }

  @Builder
  private taskDetailSheet() {
    Column({ space: 14 }) {
      Row({ space: 10 }) {
        Column({ space: 2 }) {
          Text(this.currentJobTitle())
            .fontSize(18)
            .fontWeight(FontWeight.Bold)
            .fontColor($r('app.color.text_primary'))
          if (this.snapshot && this.snapshot.job.stage.length > 0) {
            Text(this.snapshot.job.stage)
              .fontSize(12.5)
              .fontColor($r('app.color.text_secondary'))
              .maxLines(2)
              .textOverflow({ overflow: TextOverflow.Ellipsis })
          }
        }
        .alignItems(HorizontalAlign.Start)
        .layoutWeight(1)

        if (this.snapshot?.job.running) {
          Button(this.jobCancelling ? $r('app.string.common_cancelling') : $r('app.string.sheet_task_cancel'))
            .height(32)
            .fontSize(12.5)
            .borderRadius(16)
            .backgroundColor($r('app.color.danger_soft'))
            .fontColor($r('app.color.status_danger'))
            .enabled(!this.jobCancelling)
            .onClick(() => this.onCancelCurrentJob())
        } else {
          Button($r('app.string.common_close'))
            .height(32)
            .fontSize(12.5)
            .borderRadius(16)
            .backgroundColor($r('app.color.inset_background'))
            .fontColor($r('app.color.text_primary'))
            .onClick(() => {
              this.taskSheetVisible = false;
            })
        }
      }
      .width('100%')

      if (this.snapshot) {
        Row({ space: 10 }) {
          Progress({ value: this.snapshot.job.progress, total: 100, type: ProgressType.Linear })
            .layoutWeight(1)
            .color(this.snapshot.job.running || this.snapshot.job.ok
              ? $r('sys.color.ohos_id_color_emphasize')
              : $r('app.color.status_danger'))
          Text(`${this.snapshot.job.progress}%`)
            .fontSize(13)
            .fontWeight(FontWeight.Medium)
            .fontFamily('monospace')
            .fontColor($r('app.color.text_secondary'))
        }
        .width('100%')
        .alignItems(VerticalAlign.Center)
      }

      if (this.installQueue.length > 0) {
        Column({ space: 8 }) {
          Row() {
            Text(this.tr($r('app.string.sheet_task_queue_header'), this.queueDoneCount(), this.installQueue.length))
              .fontSize(13.5)
              .fontWeight(FontWeight.Medium)
              .fontColor($r('app.color.text_primary'))
            Blank()
            Text(this.hasActiveInstallQueue() ? $r('app.string.sheet_task_clear_pending') : $r('app.string.common_clear'))
              .fontSize(12)
              .fontColor($r('sys.color.ohos_id_color_emphasize'))
              .onClick(() => this.onClearInstallQueue())
          }
          .width('100%')

          Column({ space: 6 }) {
            ForEach(this.installQueue, (item: QueuedInstallItem) => {
              Row({ space: 10 }) {
                if (item.status === 'copying' || item.status === 'installing') {
                  LoadingProgress()
                    .width(15)
                    .height(15)
                    .color($r('sys.color.ohos_id_color_emphasize'))
                } else {
                  SymbolGlyph(item.status === 'done'
                    ? $r('sys.symbol.checkmark_circle_fill')
                    : (item.status === 'failed'
                      ? $r('sys.symbol.xmark_circle_fill')
                      : $r('sys.symbol.clock')))
                    .fontSize(16)
                    .fontColor([item.status === 'done'
                      ? $r('app.color.status_success')
                      : (item.status === 'failed'
                        ? $r('app.color.status_danger')
                        : $r('app.color.text_secondary'))])
                }
                Column({ space: 2 }) {
                  Text(item.name)
                    .fontSize(13)
                    .fontWeight(FontWeight.Medium)
                    .fontColor($r('app.color.text_primary'))
                    .maxLines(1)
                    .textOverflow({ overflow: TextOverflow.Ellipsis })
                  Text(this.queueStatusLabel(item))
                    .fontSize(11)
                    .fontColor(item.status === 'failed'
                      ? $r('app.color.status_danger')
                      : $r('app.color.text_secondary'))
                    .maxLines(1)
                    .textOverflow({ overflow: TextOverflow.Ellipsis })
                }
                .alignItems(HorizontalAlign.Start)
                .layoutWeight(1)

                if (item.status === 'pending') {
                  Text($r('app.string.common_remove'))
                    .fontSize(12)
                    .fontColor($r('app.color.text_secondary'))
                    .onClick(() => this.onRemoveQueuedItem(item.id))
                }
              }
              .width('100%')
              .padding({ left: 10, right: 10, top: 8, bottom: 8 })
              .backgroundColor($r('app.color.inset_background'))
              .borderRadius(10)
            }, (item: QueuedInstallItem) => `${item.id}_${item.status}_${item.error}`)
          }
          .width('100%')
        }
        .width('100%')
      }

      if (this.snapshot && this.snapshot.job.logs.length > 0) {
        Column({ space: 6 }) {
          Text($r('app.string.sheet_task_live_logs'))
            .fontSize(13)
            .fontWeight(FontWeight.Medium)
            .fontColor($r('app.color.text_secondary'))
            .width('100%')
          Scroll() {
            Column({ space: 2 }) {
              ForEach(this.snapshot.job.logs.slice(-40), (line: string) => {
                Text(line)
                  .fontSize(10.5)
                  .fontFamily('monospace')
                  .fontColor($r('app.color.log_text'))
                  .width('100%')
              })
            }
            .width('100%')
            .padding(10)
          }
          .width('100%')
          .layoutWeight(1)
          .backgroundColor($r('app.color.log_background'))
          .borderRadius(12)
        }
        .width('100%')
        .layoutWeight(1)
      }
    }
    .width('100%')
    .height('100%')
    .padding({ left: 18, right: 18, top: 18, bottom: Math.max(20, this.safeBottom + 12) })
    .backgroundColor($r('app.color.page_background'))
  }

  @Builder
  private rootfsTreePickerSheet() {
    Column({ space: 12 }) {
      Row({ space: 10 }) {
        Column({ space: 2 }) {
          Text($r('app.string.sheet_rootfs_title'))
            .fontSize(17)
            .fontWeight(FontWeight.Bold)
            .fontColor($r('app.color.text_primary'))
          Text(this.rootfsTreeIpswName
            ? this.tr($r('app.string.sheet_rootfs_firmware'), this.rootfsTreeIpswName)
            : $r('app.string.sheet_rootfs_subtitle'))
            .fontSize(11.5)
            .fontColor($r('app.color.text_secondary'))
            .maxLines(1)
            .textOverflow({ overflow: TextOverflow.Ellipsis })
        }
        .alignItems(HorizontalAlign.Start)
        .layoutWeight(1)

        Button($r('app.string.common_cancel'))
          .height(32)
          .fontSize(13)
          .borderRadius(16)
          .backgroundColor($r('app.color.inset_background'))
          .fontColor($r('app.color.text_primary'))
          .onClick(() => this.onDismissRootfsTreePicker(true))
      }
      .width('100%')

      Row({ space: 8 }) {
        Text(this.rootfsSelectedPaths.length === 0
          ? $r('app.string.sheet_rootfs_none_selected')
          : (this.isAllTopLevelRootfsSelected()
            ? $r('app.string.sheet_rootfs_all_selected')
            : this.tr($r('app.string.sheet_rootfs_count_selected'), this.rootfsSelectedPaths.length)))
          .fontSize(12.5)
          .fontWeight(FontWeight.Medium)
          .fontColor(this.rootfsSelectedPaths.length > 0
            ? $r('sys.color.ohos_id_color_emphasize')
            : $r('app.color.text_secondary'))
        Blank()
        Button($r('app.string.common_select_all'))
          .height(28)
          .fontSize(12)
          .borderRadius(14)
          .backgroundColor($r('app.color.inset_background'))
          .fontColor($r('app.color.text_primary'))
          .enabled(!this.rootfsTreeLoading && this.rootfsTreeNodes.length > 0)
          .onClick(() => this.onSelectAllRootfsTopLevel())
        Button($r('app.string.common_clear'))
          .height(28)
          .fontSize(12)
          .borderRadius(14)
          .backgroundColor($r('app.color.inset_background'))
          .fontColor($r('app.color.text_primary'))
          .enabled(this.rootfsSelectedPaths.length > 0)
          .onClick(() => this.onClearRootfsSelection())
      }
      .width('100%')

      if (this.rootfsTreeLoading) {
        Column({ space: 10 }) {
          LoadingProgress()
            .width(32)
            .height(32)
            .color($r('sys.color.ohos_id_color_emphasize'))
          Text($r('app.string.sheet_rootfs_loading'))
            .fontSize(13)
            .fontColor($r('app.color.text_secondary'))
        }
        .width('100%')
        .layoutWeight(1)
        .justifyContent(FlexAlign.Center)
      } else if (this.rootfsTreeError.length > 0) {
        Column({ space: 10 }) {
          SymbolGlyph($r('sys.symbol.exclamationmark_circle'))
            .fontSize(28)
            .fontColor([$r('app.color.status_danger')])
          Text(this.rootfsTreeError)
            .fontSize(13)
            .fontColor($r('app.color.status_danger'))
            .textAlign(TextAlign.Center)
        }
        .width('100%')
        .layoutWeight(1)
        .justifyContent(FlexAlign.Center)
        .padding(16)
      } else {
        List({ space: 2 }) {
          ForEach(this.rootfsTreeNodes, (node: RootfsVisibleNode) => {
            ListItem() {
              Row({ space: 6 }) {
                if (node.hasChildren) {
                  Row() {
                    if (node.loading) {
                      LoadingProgress()
                        .width(14)
                        .height(14)
                        .color($r('app.color.text_secondary'))
                    } else {
                      SymbolGlyph(node.expanded ? $r('sys.symbol.chevron_down') : $r('sys.symbol.chevron_right'))
                        .fontSize(14)
                        .fontColor([$r('app.color.text_secondary')])
                    }
                  }
                  .width(26)
                  .height(36)
                  .justifyContent(FlexAlign.Center)
                  .onClick(() => this.onToggleExpandRootfsNode(node))
                } else {
                  Blank().width(26)
                }

                Row({ space: 8 }) {
                  SymbolGlyph(
                    node.checkState === 'checked'
                      ? $r('sys.symbol.checkmark_square_fill')
                      : (node.checkState === 'partial'
                        ? $r('sys.symbol.minus_square_fill')
                        : $r('sys.symbol.square'))
                  )
                    .fontSize(19)
                    .fontColor([
                      node.checkState === 'unchecked'
                        ? $r('app.color.text_secondary')
                        : $r('sys.color.ohos_id_color_emphasize')
                    ])

                  Column({ space: 1 }) {
                    Text(node.name)
                      .fontSize(14)
                      .fontWeight(node.depth === 0 ? FontWeight.Medium : FontWeight.Normal)
                      .fontColor($r('app.color.text_primary'))
                      .maxLines(1)
                      .textOverflow({ overflow: TextOverflow.Ellipsis })
                    if (node.hint.length > 0) {
                      Text(node.hint)
                        .fontSize(11)
                        .fontColor($r('app.color.text_secondary'))
                        .maxLines(1)
                    }
                  }
                  .alignItems(HorizontalAlign.Start)
                  .layoutWeight(1)
                }
                .layoutWeight(1)
                .height(42)
                .alignItems(VerticalAlign.Center)
                .onClick(() => this.toggleRootfsNodeSelection(node.path))
              }
              .width('100%')
              .padding({ left: 6 + node.depth * 18, right: 10 })
              .backgroundColor(node.checkState === 'checked'
                ? $r('app.color.inset_background')
                : Color.Transparent)
              .borderRadius(10)
            }
          }, (node: RootfsVisibleNode) => `${node.path}:${node.expanded ? 1 : 0}:${node.loading ? 1 : 0}:${node.checkState}`)
        }
        .width('100%')
        .layoutWeight(1)
        .scrollBar(BarState.Auto)
        .padding({ top: 4, bottom: 4 })
        .backgroundColor($r('app.color.card_background'))
        .borderRadius(14)
        .border({ width: 0.5, color: $r('app.color.border_subtle') })
      }

      Button(this.rootfsSelectedPaths.length === 0
        ? $r('app.string.sheet_rootfs_btn_none')
        : (this.isAllTopLevelRootfsSelected()
          ? $r('app.string.sheet_rootfs_btn_all')
          : this.tr($r('app.string.sheet_rootfs_btn_selected'), this.rootfsSelectedPaths.length)))
        .width('100%')
        .height(44)
        .fontSize(14.5)
        .fontWeight(FontWeight.Medium)
        .borderRadius(12)
        .enabled(!this.rootfsTreeLoading && this.rootfsSelectedPaths.length > 0)
        .opacity((!this.rootfsTreeLoading && this.rootfsSelectedPaths.length > 0) ? 1 : 0.45)
        .onClick(() => this.onConfirmRootfsTreeRebuild())
    }
    .width('100%')
    .height('100%')
    .padding({ left: 18, right: 18, top: 18, bottom: Math.max(18, this.safeBottom + 12) })
    .backgroundColor($r('app.color.page_background'))
  }

  // =========================================================================
  // Global Sticky Bottom Task Dock
  // =========================================================================

  @Builder
  private globalTaskDock() {
    if (this.snapshot && this.shouldShowTaskDock()) {
      Column({ space: 6 }) {
        Row({ space: 10 }) {
          if (this.snapshot.job.running || this.hasActiveInstallQueue()) {
            LoadingProgress()
              .width(18)
              .height(18)
              .color($r('sys.color.ohos_id_color_emphasize'))
          } else {
            SymbolGlyph(this.snapshot.job.ok
              ? $r('sys.symbol.checkmark_circle_fill')
              : $r('sys.symbol.xmark_circle_fill'))
              .fontSize(18)
              .fontColor([this.snapshot.job.ok ? $r('app.color.status_success') : $r('app.color.status_danger')])
          }

          Column({ space: 2 }) {
            Row({ space: 6 }) {
              Text(this.currentJobTitle())
                .fontSize(13.5)
                .fontWeight(FontWeight.Medium)
                .fontColor($r('app.color.text_primary'))
                .maxLines(1)
                .textOverflow({ overflow: TextOverflow.Ellipsis })
              if (this.installQueue.length > 1) {
                Text(`${this.queueDoneCount()}/${this.installQueue.length}`)
                  .fontSize(11)
                  .fontFamily('monospace')
                  .fontColor($r('sys.color.ohos_id_color_emphasize'))
                  .padding({ left: 6, right: 6, top: 1, bottom: 1 })
                  .backgroundColor($r('app.color.inset_background'))
                  .borderRadius(6)
              }
            }
            Text(this.snapshot.job.stage || (this.snapshot.job.error || $r('app.string.dock_tap_for_logs')))
              .fontSize(11.5)
              .fontColor(this.snapshot.job.running || this.snapshot.job.ok
                ? $r('app.color.text_secondary')
                : $r('app.color.status_danger'))
              .maxLines(1)
              .textOverflow({ overflow: TextOverflow.Ellipsis })
          }
          .alignItems(HorizontalAlign.Start)
          .layoutWeight(1)
          .onClick(() => {
            this.taskSheetVisible = true;
          })

          if (this.snapshot.job.running) {
            Text(`${this.snapshot.job.progress}%`)
              .fontSize(12)
              .fontWeight(FontWeight.Medium)
              .fontFamily('monospace')
              .fontColor($r('sys.color.ohos_id_color_emphasize'))
            Button(this.jobCancelling ? '...' : $r('app.string.common_cancel'))
              .height(28)
              .fontSize(11.5)
              .borderRadius(14)
              .padding({ left: 10, right: 10 })
              .backgroundColor($r('app.color.danger_soft'))
              .fontColor($r('app.color.status_danger'))
              .enabled(!this.jobCancelling)
              .onClick(() => this.onCancelCurrentJob())
          } else {
            Button($r('app.string.common_details'))
              .height(28)
              .fontSize(11.5)
              .borderRadius(14)
              .padding({ left: 10, right: 10 })
              .backgroundColor($r('app.color.inset_background'))
              .fontColor($r('app.color.text_primary'))
              .onClick(() => {
                this.taskSheetVisible = true;
              })
            SymbolGlyph($r('sys.symbol.xmark_circle'))
              .fontSize(18)
              .fontColor([$r('app.color.text_secondary')])
              .onClick(() => {
                this.taskDockDismissed = true;
              })
          }
        }
        .width('100%')
        .alignItems(VerticalAlign.Center)

        if (this.snapshot.job.running) {
          Progress({ value: this.snapshot.job.progress, total: 100, type: ProgressType.Linear })
            .width('100%')
            .height(3)
            .color($r('sys.color.ohos_id_color_emphasize'))
        }
      }
      .width('100%')
      .padding({ left: 16, right: 16, top: 11, bottom: 11 })
      .backgroundEffect({
        radius: 36,
        saturation: 1.25,
        brightness: 1.02,
        color: $r('app.color.float_bar_blur')
      })
      .borderRadius(24)
      .border({ width: 0.75, color: $r('app.color.glass_rim') })
      .shadow({ radius: 18, offsetY: 6, color: $r('app.color.float_shadow') })
    }
  }

  // =========================================================================
  // Mode A: First-Time Setup Wizard (3 focused steps)
  // =========================================================================

  @Builder
  private wizardConnectStep() {
    Column({ space: 14 }) {
      Column({ space: 6 }) {
        Text($r('app.string.wizard_connect_title'))
          .fontSize(24)
          .fontWeight(FontWeight.Bold)
          .fontColor($r('app.color.text_primary'))
          .width('100%')
        Text($r('app.string.wizard_connect_desc'))
          .fontSize(13)
          .lineHeight(20)
          .fontColor($r('app.color.text_secondary'))
          .width('100%')
      }
      .width('100%')

      Column({ space: 10 }) {
        Text($r('app.string.wizard_connect_addr_label'))
          .fontSize(13)
          .fontWeight(FontWeight.Medium)
          .fontColor($r('app.color.text_secondary'))
          .width('100%')

        TextInput({ placeholder: $r('app.string.wizard_connect_addr_placeholder'), text: this.hdcAddrInput })
          .width('100%')
          .height(44)
          .fontColor($r('app.color.text_primary'))
          .placeholderColor($r('app.color.text_secondary'))
          .backgroundColor($r('app.color.inset_background'))
          .borderRadius(12)
          .onChange((val: string) => {
            this.hdcAddrInput = val;
          })

        Button() {
          Row({ space: 6 }) {
            SymbolGlyph($r('sys.symbol.wifi'))
              .fontSize(16)
              .fontColor(['#FFFFFF'])
            Text(this.connecting
              ? $r('app.string.wizard_connect_btn_connecting')
              : (this.snapshot?.device.connected
                ? $r('app.string.wizard_connect_btn_reconnect')
                : $r('app.string.wizard_connect_btn_connect')))
              .fontSize(15)
              .fontWeight(FontWeight.Medium)
              .fontColor('#FFFFFF')
          }
        }
          .width('100%')
          .height(44)
          .borderRadius(12)
          .backgroundColor($r('sys.color.ohos_id_color_emphasize'))
          .enabled(!this.connecting)
          .onClick(() => this.onConnectHdc())
      }
      .width('100%')
      .padding(16)
      .backgroundColor($r('app.color.card_background'))
      .borderRadius(20)

      if (this.snapshot) {
        Column({ space: 4 }) {
          CheckItemRow({
            title: $r('app.string.check_hdc_title'),
            detail: this.snapshot.device.connected
              ? `${this.snapshot.device.model} · ${this.snapshot.device.addr}`
              : (this.snapshot.device.lastError || $r('app.string.check_hdc_not_connected')),
            ok: this.snapshot.device.connected
          })
          Divider().color($r('app.color.border_subtle'))
          CheckItemRow({
            title: $r('app.string.check_udid_title'),
            detail: this.snapshot.device.udid || $r('app.string.check_udid_auto'),
            ok: this.snapshot.device.udid.length > 0
          })
          Divider().color($r('app.color.border_subtle'))
          CheckItemRow({
            title: $r('app.string.check_storage_title'),
            detail: this.tr($r('app.string.check_storage_detail'), this.fmtBytes(this.snapshot.device.freeBytes)),
            ok: this.snapshot.device.freeBytes >= 8 * 1024 * 1024 * 1024
          })
          Divider().color($r('app.color.border_subtle'))
          CheckItemRow({
            title: $r('app.string.check_templates_title'),
            detail: this.snapshot.templatesReady ? $r('app.string.common_ready') : $r('app.string.check_templates_missing'),
            ok: this.snapshot.templatesReady
          })
        }
        .width('100%')
        .padding(16)
        .backgroundColor($r('app.color.card_background'))
        .borderRadius(18)
        .border({ width: 0.5, color: $r('app.color.border_subtle') })
      }
    }
    .width('100%')
  }

  @Builder
  private wizardSignStep() {
    Column({ space: 14 }) {
      Column({ space: 6 }) {
        Text($r('app.string.wizard_sign_title'))
          .fontSize(24)
          .fontWeight(FontWeight.Bold)
          .fontColor($r('app.color.text_primary'))
          .width('100%')
        Text($r('app.string.wizard_sign_desc'))
          .fontSize(13)
          .lineHeight(20)
          .fontColor($r('app.color.text_secondary'))
          .width('100%')
      }
      .width('100%')

      if (this.snapshot) {
        Column({ space: 12 }) {
          CheckItemRow({
            title: $r('app.string.check_cert_title'),
            detail: this.formatSigningSummary(this.snapshot.signingSummary),
            ok: this.snapshot.signingReady
          })
          if (this.snapshot.huaweiAuth.authenticated) {
            Divider().color($r('app.color.border_subtle'))
            CheckItemRow({
              title: $r('app.string.check_huawei_account_title'),
              detail: this.tr(
                this.snapshot.huaweiAuth.realName
                  ? $r('app.string.huawei_account_verified')
                  : $r('app.string.huawei_account_unverified'),
                this.snapshot.huaweiAuth.userName
              ),
              ok: true
            })
          }
          Button() {
            Row({ space: 6 }) {
              SymbolGlyph($r('sys.symbol.person'))
                .fontSize(16)
                .fontColor(['#FFFFFF'])
              Text(this.snapshot.signingReady ? $r('app.string.btn_refresh_cert') : $r('app.string.btn_sign_in_huawei'))
                .fontSize(15)
                .fontWeight(FontWeight.Medium)
                .fontColor('#FFFFFF')
            }
          }
            .width('100%')
            .height(44)
            .borderRadius(12)
            .backgroundColor($r('sys.color.ohos_id_color_emphasize'))
            .enabled(this.snapshot.device.connected && !this.snapshot.job.running)
            .onClick(() => this.onStartHuaweiSign())
        }
        .width('100%')
        .padding(16)
        .backgroundColor($r('app.color.card_background'))
        .borderRadius(18)
        .border({ width: 0.5, color: $r('app.color.border_subtle') })
      }
    }
    .width('100%')
  }

  @Builder
  private wizardFirmwareStep() {
    Column({ space: 14 }) {
      Column({ space: 6 }) {
        Text($r('app.string.wizard_firmware_title'))
          .fontSize(24)
          .fontWeight(FontWeight.Bold)
          .fontColor($r('app.color.text_primary'))
          .width('100%')
        Text($r('app.string.wizard_firmware_desc'))
          .fontSize(13)
          .lineHeight(20)
          .fontColor($r('app.color.text_secondary'))
          .width('100%')
      }
      .width('100%')

      if (this.snapshot && this.snapshot.device.hasIoscache && !this.snapshot.ioscacheSoReady) {
        Column({ space: 10 }) {
          Row({ space: 8 }) {
            SymbolGlyph($r('sys.symbol.exclamationmark_triangle_fill'))
              .fontSize(18)
              .fontColor([$r('app.color.status_warning')])
            Text($r('app.string.cache_update_title'))
              .fontSize(15)
              .fontWeight(FontWeight.Bold)
              .fontColor($r('app.color.text_primary'))
              .layoutWeight(1)
            Text($r('app.string.common_required'))
              .fontSize(11)
              .fontWeight(FontWeight.Medium)
              .fontColor($r('app.color.status_warning'))
              .padding({ left: 7, right: 7, top: 2, bottom: 2 })
              .backgroundColor($r('app.color.inset_background'))
              .borderRadius(6)
          }
          .width('100%')

          Text($r('app.string.cache_update_desc'))
            .fontSize(12.5)
            .fontColor($r('app.color.text_secondary'))
            .lineHeight(18)
            .width('100%')

          Button($r('app.string.cache_update_btn'))
            .width('100%')
            .height(42)
            .fontSize(14)
            .fontWeight(FontWeight.Medium)
            .borderRadius(12)
            .backgroundColor($r('app.color.status_warning'))
            .fontColor('#FFFFFF')
            .enabled(this.snapshot.device.connected && this.snapshot.signingReady && !this.snapshot.job.running)
            .onClick(() => this.onPickIpswAndUpdateComponent('ioscache'))
        }
        .width('100%')
        .padding(16)
        .backgroundColor($r('app.color.card_background'))
        .borderRadius(18)
        .border({ width: 1.2, color: $r('app.color.status_warning') })
      }

      this.ipswImportCard()

      this.vmComponentsCard()

      this.globalRuntimeCard()
    }
    .width('100%')
  }

  // =========================================================================
  // Mode B: Daily 3-Tab Console (Tab 0: 应用, Tab 1: 环境, Tab 2: 设置)
  // =========================================================================

  @Builder
  private setupChecklistBanner() {
    if (this.snapshot && (!this.snapshot.device.connected || !this.snapshot.signingReady)) {
      Column({ space: 10 }) {
        if (!this.snapshot.device.connected) {
          Row({ space: 8 }) {
            SymbolGlyph($r('sys.symbol.link'))
              .fontSize(17)
              .fontColor([$r('app.color.status_warning')])
            Text($r('app.string.wizard_connect_title'))
              .fontSize(14.5)
              .fontWeight(FontWeight.Bold)
              .fontColor($r('app.color.text_primary'))
              .layoutWeight(1)
            Text($r('app.string.common_disconnected'))
              .fontSize(11)
              .fontWeight(FontWeight.Medium)
              .fontColor($r('app.color.status_warning'))
              .padding({ left: 7, right: 7, top: 2, bottom: 2 })
              .backgroundColor($r('app.color.inset_background'))
              .borderRadius(6)
          }
          .width('100%')

          Row({ space: 8 }) {
            TextInput({ placeholder: $r('app.string.settings_hdc_placeholder'), text: this.hdcAddrInput })
              .layoutWeight(1)
              .height(38)
              .fontSize(13.5)
              .fontColor($r('app.color.text_primary'))
              .placeholderColor($r('app.color.text_secondary'))
              .backgroundColor($r('app.color.inset_background'))
              .borderRadius(10)
              .onChange((val: string) => {
                this.hdcAddrInput = val;
              })
            Button(this.connecting ? $r('app.string.common_connecting') : $r('app.string.wizard_connect_btn_connect'))
              .height(38)
              .fontSize(13)
              .fontWeight(FontWeight.Medium)
              .borderRadius(10)
              .padding({ left: 14, right: 14 })
              .backgroundColor($r('sys.color.ohos_id_color_emphasize'))
              .fontColor('#FFFFFF')
              .enabled(!this.connecting)
              .onClick(() => this.onConnectHdc())
          }
          .width('100%')
        } else if (!this.snapshot.signingReady) {
          Row({ space: 8 }) {
            SymbolGlyph($r('sys.symbol.key_shield'))
              .fontSize(17)
              .fontColor([$r('app.color.status_warning')])
            Text($r('app.string.wizard_sign_title'))
              .fontSize(14.5)
              .fontWeight(FontWeight.Bold)
              .fontColor($r('app.color.text_primary'))
              .layoutWeight(1)
          }
          .width('100%')

          Button($r('app.string.btn_sign_in_huawei'))
            .width('100%')
            .height(38)
            .fontSize(13.5)
            .fontWeight(FontWeight.Medium)
            .borderRadius(10)
            .backgroundColor($r('sys.color.ohos_id_color_emphasize'))
            .fontColor('#FFFFFF')
            .enabled(!this.snapshot.job.running)
            .onClick(() => this.onStartHuaweiSign())
        }
      }
      .width('100%')
      .padding(14)
      .backgroundColor($r('app.color.card_background'))
      .borderRadius(18)
      .border({ width: 1, color: $r('app.color.status_warning') })
    }
  }

  @Builder
  private appsTab() {
    if (this.snapshot) {
      Column({ space: 14 }) {
        this.activeVmCard()
        this.setupChecklistBanner()
        // Optional runtime update banner
        if (this.snapshot.runtimeUpdateAvailable) {
          Column({ space: 10 }) {
            Row({ space: 8 }) {
              SymbolGlyph($r('sys.symbol.arrow_up_circle_fill'))
                .fontSize(18)
                .fontColor([$r('app.color.status_success')])
              Text($r('app.string.update_banner_title'))
                .fontSize(14.5)
                .fontWeight(FontWeight.Bold)
                .fontColor($r('app.color.update_card_title'))
                .layoutWeight(1)
              Text(`${this.snapshot.device.versionCode} → ${this.snapshot.bundledVersionCode}`)
                .fontSize(11)
                .fontWeight(FontWeight.Medium)
                .fontFamily('monospace')
                .fontColor($r('app.color.update_badge_text'))
                .padding({ left: 7, right: 7, top: 2, bottom: 2 })
                .backgroundColor($r('app.color.update_badge_bg'))
                .borderRadius(6)
            }
            .width('100%')

            Button($r('app.string.update_banner_btn'))
              .width('100%')
              .height(38)
              .fontSize(14)
              .fontWeight(FontWeight.Medium)
              .borderRadius(11)
              .backgroundColor($r('app.color.update_button_bg'))
              .fontColor('#FFFFFF')
              .enabled(this.snapshot.device.connected && this.snapshot.signingReady && !this.snapshot.job.running)
              .onClick(() => this.onUpdateRuntime())
          }
          .width('100%')
          .padding(14)
          .backgroundColor($r('app.color.update_card_bg'))
          .borderRadius(18)
          .border({ width: 1, color: $r('app.color.update_card_border') })
        }

        // Optional iossystm update banner (shown when launchd prune stamp changes)
        if (this.snapshot.iossystmUpdateAvailable) {
          Column({ space: 10 }) {
            Row({ space: 8 }) {
              SymbolGlyph($r('sys.symbol.arrow_up_circle_fill'))
                .fontSize(18)
                .fontColor([$r('app.color.status_success')])
              Text('发现新版系统守护 (iossystm)')
                .fontSize(14.5)
                .fontWeight(FontWeight.Bold)
                .fontColor($r('app.color.update_card_title'))
                .layoutWeight(1)
              if (this.snapshot.expectedIossystmVersion) {
                Text(this.snapshot.expectedIossystmVersion)
                  .fontSize(11)
                  .fontWeight(FontWeight.Medium)
                  .fontFamily('monospace')
                  .fontColor($r('app.color.update_badge_text'))
                  .padding({ left: 7, right: 7, top: 2, bottom: 2 })
                  .backgroundColor($r('app.color.update_badge_bg'))
                  .borderRadius(6)
              }
            }
            .width('100%')

            Button('立即重建系统守护 (iossystm)')
              .width('100%')
              .height(38)
              .fontSize(14)
              .fontWeight(FontWeight.Medium)
              .borderRadius(11)
              .backgroundColor($r('app.color.update_button_bg'))
              .fontColor('#FFFFFF')
              .enabled(this.snapshot.device.connected && this.snapshot.signingReady && !this.snapshot.job.running)
              .onClick(() => this.onPickIpswAndUpdateComponent('iossystm'))
          }
          .width('100%')
          .padding(14)
          .backgroundColor($r('app.color.update_card_bg'))
          .borderRadius(18)
          .border({ width: 1, color: $r('app.color.update_card_border') })
        }

        // ClashBox-inspired 2-column Bento Overview Row
        Row({ space: 12 }) {
          // Left Bento Card: Harmonios Runtime / Active VM Status
          Column({ space: 6 }) {
            Row({ space: 6 }) {
              Text(this.isActiveVmInstalled() ? $r('app.string.bento_env_title') : `${this.activeVmOsName()} 环境`)
                .fontSize(13)
                .fontWeight(FontWeight.Medium)
                .fontColor($r('app.color.text_secondary'))
              Blank()
              Row()
                .width(7)
                .height(7)
                .borderRadius(4)
                .backgroundColor(this.isActiveVmInstalled() ? $r('app.color.status_success') : $r('app.color.status_warning'))
            }
            .width('100%')

            Text(
              !this.isActiveVmInstalled()
                ? '待安装镜像'
                : `${this.activeVmOsName()} ${this.activeVm().ipswVersion}`
            )
              .fontSize(this.isActiveVmInstalled() ? 19 : 17)
              .fontWeight(FontWeight.Bold)
              .fontColor($r('app.color.text_primary'))
              .maxLines(1)
              .width('100%')

            Blank()

            Row() {
              Blank()
              if (this.isActiveVmInstalled()) {
                Button($r('app.string.bento_env_open_btn'))
                  .height(30)
                  .fontSize(12)
                  .fontWeight(FontWeight.Medium)
                  .borderRadius(15)
                  .padding({ left: 12, right: 12 })
                  .backgroundColor($r('app.color.inset_background'))
                  .fontColor($r('sys.color.ohos_id_color_emphasize'))
                  .onClick(() => this.onOpenHarmonios())
              } else {
                Button('安装镜像')
                  .height(30)
                  .fontSize(12)
                  .fontWeight(FontWeight.Medium)
                  .borderRadius(15)
                  .padding({ left: 12, right: 12 })
                  .backgroundColor('#D97706')
                  .fontColor('#FFFFFF')
                  .onClick(() => this.onInstallImageForVm(this.activeVm()))
              }
            }
            .width('100%')
          }
          .alignItems(HorizontalAlign.Start)
          .layoutWeight(1)
          .height(124)
          .padding(14)
          .backgroundColor($r('app.color.card_background'))
          .borderRadius(20)
          .border({ width: 0.6, color: $r('app.color.card_rim') })

          // Right Bento Card: Apps & Quick Install
          Column({ space: 6 }) {
            Row({ space: 6 }) {
              Text($r('app.string.bento_apps_title'))
                .fontSize(13)
                .fontWeight(FontWeight.Medium)
                .fontColor($r('app.color.text_secondary'))
              Blank()
              Text(
                this.isActiveVmWatch() || this.isTvInstance()
                  ? this.activeVmOsName()
                  : (this.activeVm().osType === 'ipados'
                    ? 'iPadOS'
                    : (this.snapshot.jailbreak?.sileoEnabled ? 'JB' : 'iOS'))
              )
                .fontSize(10.5)
                .fontWeight(FontWeight.Bold)
                .fontColor(!this.isActiveVmWatch() && this.activeVm().osType === 'ios' && this.snapshot.jailbreak?.sileoEnabled
                  ? $r('app.color.status_success')
                  : $r('sys.color.ohos_id_color_emphasize'))
                .padding({ left: 6, right: 6, top: 1, bottom: 1 })
                .backgroundColor($r('app.color.inset_background'))
                .borderRadius(6)
            }
            .width('100%')

            Text(this.tr($r('app.string.bento_apps_counts'), this.activeVmUserApps().length, this.activeVmSystemApps().length))
              .fontSize(15.5)
              .fontWeight(FontWeight.Bold)
              .fontColor($r('app.color.text_primary'))
              .maxLines(1)
              .width('100%')

            Blank()

            Row() {
              Blank()
              Button(this.hasActiveInstallQueue() ? $r('app.string.bento_apps_add_more') : $r('app.string.bento_apps_install'))
                .height(30)
                .fontSize(12)
                .fontWeight(FontWeight.Medium)
                .borderRadius(15)
                .padding({ left: 12, right: 12 })
                .backgroundColor($r('app.color.inset_background'))
                .fontColor($r('sys.color.ohos_id_color_emphasize'))
                .enabled(this.isActiveVmInstalled() && !this.isActiveVmWatch() && !this.isTvInstance() && this.snapshot.device.connected && this.snapshot.signingReady && this.snapshot.ioscacheSoReady && !this.isNonIpaJobRunning())
                .opacity((this.isActiveVmInstalled() && !this.isActiveVmWatch() && !this.isTvInstance() && this.snapshot.device.connected && this.snapshot.signingReady && this.snapshot.ioscacheSoReady && !this.isNonIpaJobRunning()) ? 1 : 0.45)
                .onClick(() => this.onPickAndInstallIpa())
            }
            .width('100%')
          }
          .alignItems(HorizontalAlign.Start)
          .layoutWeight(1)
          .height(124)
          .padding(14)
          .backgroundColor($r('app.color.card_background'))
          .borderRadius(20)
          .border({ width: 0.6, color: $r('app.color.card_rim') })
        }
        .width('100%')

        // Search bar when there are plenty of apps
        if ((this.activeVmUserApps().length + this.activeVmSystemApps().length) >= 6) {
          Row({ space: 8 }) {
            TextInput({ placeholder: $r('app.string.apps_search_placeholder'), text: this.appSearchQuery })
              .layoutWeight(1)
              .height(38)
              .fontSize(13.5)
              .backgroundColor(Color.Transparent)
              .fontColor($r('app.color.text_primary'))
              .placeholderColor($r('app.color.text_secondary'))
              .onChange((val: string) => {
                this.appSearchQuery = val;
              })
            if (this.appSearchQuery.length > 0) {
              SymbolGlyph($r('sys.symbol.xmark_circle_fill'))
                .fontSize(16)
                .fontColor([$r('app.color.text_secondary')])
                .onClick(() => {
                  this.appSearchQuery = '';
                })
            }
          }
          .width('100%')
          .padding({ left: 12, right: 12 })
          .backgroundColor($r('app.color.card_background'))
          .borderRadius(14)
          .border({ width: 0.5, color: $r('app.color.border_subtle') })
        }

        // User Apps Section
        Column({ space: 6 }) {
          SectionHeader({
            title: this.tr($r('app.string.apps_section_user'), this.filteredApps(this.activeVmUserApps()).length)
          })

          if (this.filteredApps(this.activeVmUserApps()).length === 0) {
            Text(
              !this.isActiveVmInstalled()
                ? `当前 ${this.activeVmOsName()} 模拟器尚未安装系统镜像，各实例应用彼此隔离`
                : (this.appSearchQuery.trim().length > 0
                  ? $r('app.string.apps_empty_search_user')
                  : $r('app.string.apps_empty_user'))
            )
              .fontSize(13)
              .fontColor($r('app.color.text_secondary'))
              .textAlign(TextAlign.Center)
              .width('100%')
              .padding({ top: 22, bottom: 22, left: 16, right: 16 })
              .backgroundColor($r('app.color.card_background'))
              .borderRadius(18)
              .border({ width: 0.5, color: $r('app.color.border_subtle') })
          } else {
            Column() {
              ForEach(this.filteredApps(this.activeVmUserApps()), (app: InstalledGuestItem, idx: number) => {
                if (idx > 0) {
                  Divider().color($r('app.color.border_subtle'))
                }
                this.installedAppRow(app)
              }, (app: InstalledGuestItem) => `${app.category ?? 'user'}_${app.bundleId}_${app.containerUuid ?? ''}_${app.moduleName}_${app.iconPath ?? ''}`)
            }
            .width('100%')
            .padding({ left: 14, right: 14 })
            .backgroundColor($r('app.color.card_background'))
            .borderRadius(18)
            .border({ width: 0.5, color: $r('app.color.border_subtle') })
          }
        }
        .width('100%')

        // System Apps Section (collapsed by default, auto-expands on search)
        if (this.activeVmSystemApps().length > 0) {
          Column({ space: 6 }) {
            Row() {
              Text(this.tr($r('app.string.apps_section_system'), this.filteredApps(this.activeVmSystemApps()).length))
                .fontSize(13)
                .fontWeight(FontWeight.Medium)
                .fontColor($r('app.color.text_secondary'))
              Blank()
              Text(this.showSystemApps || this.appSearchQuery.trim().length > 0
                ? $r('app.string.common_collapse')
                : $r('app.string.common_expand'))
                .fontSize(12.5)
                .fontColor($r('sys.color.ohos_id_color_emphasize'))
                .padding({ left: 8, top: 2, bottom: 2 })
                .onClick(() => {
                  this.showSystemApps = !this.showSystemApps;
                })
            }
            .padding({ left: 4, right: 4 })
            .width('100%')

            if (this.showSystemApps || this.appSearchQuery.trim().length > 0) {
              if (this.filteredApps(this.activeVmSystemApps()).length === 0) {
                Text($r('app.string.apps_empty_search_system'))
                  .fontSize(13)
                  .fontColor($r('app.color.text_secondary'))
                  .textAlign(TextAlign.Center)
                  .width('100%')
                  .padding({ top: 16, bottom: 16 })
                  .backgroundColor($r('app.color.card_background'))
                  .borderRadius(18)
                  .border({ width: 0.5, color: $r('app.color.border_subtle') })
              } else {
                Column() {
                  ForEach(this.filteredApps(this.activeVmSystemApps()), (app: InstalledGuestItem, idx: number) => {
                    if (idx > 0) {
                      Divider().color($r('app.color.border_subtle'))
                    }
                    this.installedAppRow(app)
                  }, (app: InstalledGuestItem) => `${app.category ?? 'system'}_${app.bundleId}_${app.containerUuid ?? ''}_${app.moduleName}_${app.iconPath ?? ''}`)
                }
                .width('100%')
                .padding({ left: 14, right: 14 })
                .backgroundColor($r('app.color.card_background'))
                .borderRadius(18)
                .border({ width: 0.5, color: $r('app.color.border_subtle') })
              }
            }
          }
          .width('100%')
        }
      }
      .width('100%')
    }
  }

  @Builder
  private jailbreakCard() {
    if (this.snapshot) {
      Column({ space: 6 }) {
        SectionHeader({
          title: $r('app.string.jb_section_title'),
          trailing: this.snapshot.jailbreak?.sileoEnabled
            ? $r('app.string.jb_status_enabled')
            : (this.snapshot.jailbreak?.bootstrapInstalled
              ? $r('app.string.jb_status_installed')
              : $r('app.string.jb_status_disabled'))
        })

        Column({ space: 12 }) {
          Row({ space: 12 }) {
            Column({ space: 2 }) {
              Text($r('app.string.jb_sileo_title'))
                .fontSize(14.5)
                .fontWeight(FontWeight.Medium)
                .fontColor($r('app.color.text_primary'))
              Text($r('app.string.jb_sileo_desc'))
                .fontSize(12)
                .fontColor($r('app.color.text_secondary'))
                .maxLines(2)
            }
            .alignItems(HorizontalAlign.Start)
            .layoutWeight(1)

            Button(this.snapshot.jailbreak?.sileoEnabled ? $r('app.string.common_disable') : $r('app.string.common_enable'))
              .height(32)
              .fontSize(12.5)
              .fontWeight(FontWeight.Medium)
              .borderRadius(16)
              .padding({ left: 15, right: 15 })
              .backgroundColor(this.snapshot.jailbreak?.sileoEnabled
                ? $r('app.color.inset_background')
                : $r('sys.color.ohos_id_color_emphasize'))
              .fontColor(this.snapshot.jailbreak?.sileoEnabled
                ? $r('app.color.text_primary')
                : '#FFFFFF')
              .enabled(this.snapshot.device.connected && !this.snapshot.job.running)
              .opacity((this.snapshot.device.connected && !this.snapshot.job.running) ? 1 : 0.45)
              .onClick(() => {
                const cur = this.snapshot?.jailbreak?.sileoEnabled ?? false;
                this.onRequestSileoToggle(!cur);
              })
          }
          .width('100%')
          .alignItems(VerticalAlign.Center)

          if (this.snapshot.jailbreak?.sileoEnabled) {
            Divider().color($r('app.color.border_subtle'))

            Row({ space: 12 }) {
              Column({ space: 2 }) {
                Text($r('app.string.jb_tweaks_title'))
                  .fontSize(14.5)
                  .fontWeight(FontWeight.Medium)
                  .fontColor($r('app.color.text_primary'))
                Text($r('app.string.jb_tweaks_desc'))
                  .fontSize(12)
                  .fontColor($r('app.color.text_secondary'))
                  .maxLines(2)
              }
              .alignItems(HorizontalAlign.Start)
              .layoutWeight(1)

              Button(this.snapshot.jailbreak?.tweaksEnabled ? $r('app.string.common_turn_off') : $r('app.string.common_turn_on'))
                .height(32)
                .fontSize(12.5)
                .fontWeight(FontWeight.Medium)
                .borderRadius(16)
                .padding({ left: 15, right: 15 })
                .backgroundColor(this.snapshot.jailbreak?.tweaksEnabled
                  ? $r('app.color.inset_background')
                  : $r('app.color.status_warning'))
                .fontColor(this.snapshot.jailbreak?.tweaksEnabled
                  ? $r('app.color.text_primary')
                  : '#FFFFFF')
                .enabled(this.snapshot.device.connected && !this.snapshot.job.running)
                .opacity((this.snapshot.device.connected && !this.snapshot.job.running) ? 1 : 0.45)
                .onClick(() => {
                  const cur = this.snapshot?.jailbreak?.tweaksEnabled ?? false;
                  this.onRequestTweaksToggle(!cur);
                })
            }
            .width('100%')
            .alignItems(VerticalAlign.Center)

            if (this.findSileoApp() !== undefined) {
              Row({ space: 10 }) {
                Button($r('app.string.jb_btn_open_sileo'))
                  .layoutWeight(1)
                  .height(38)
                  .fontSize(13.5)
                  .fontWeight(FontWeight.Medium)
                  .borderRadius(11)
                  .backgroundColor($r('app.color.inset_background'))
                  .fontColor($r('sys.color.ohos_id_color_emphasize'))
                  .onClick(() => {
                    const sileo = this.findSileoApp();
                    if (sileo) {
                      this.onLaunchGuest(sileo);
                    }
                  })
                Button($r('app.string.jb_btn_reinstall_sileo'))
                  .layoutWeight(1)
                  .height(38)
                  .fontSize(13.5)
                  .fontWeight(FontWeight.Medium)
                  .borderRadius(11)
                  .backgroundColor($r('app.color.inset_background'))
                  .fontColor($r('app.color.text_primary'))
                  .enabled(!this.snapshot.job.running)
                  .onClick(() => this.onPickLocalSileoDeb())
              }
              .width('100%')
            } else {
              Button($r('app.string.jb_btn_pick_sileo_install'))
                .width('100%')
                .height(38)
                .fontSize(13.5)
                .fontWeight(FontWeight.Medium)
                .borderRadius(11)
                .backgroundColor($r('app.color.inset_background'))
                .fontColor($r('sys.color.ohos_id_color_emphasize'))
                .enabled(!this.snapshot.job.running)
                .onClick(() => this.onPickLocalSileoDeb())
            }
          } else {
            Button(this.snapshot.jailbreak?.localSileoDebReady
              ? $r('app.string.jb_btn_sileo_local_ready')
              : $r('app.string.jb_btn_sileo_local_pick'))
              .width('100%')
              .height(36)
              .fontSize(12.5)
              .fontWeight(FontWeight.Medium)
              .borderRadius(11)
              .backgroundColor($r('app.color.inset_background'))
              .fontColor(this.snapshot.jailbreak?.localSileoDebReady
                ? $r('app.color.status_success')
                : $r('app.color.text_secondary'))
              .enabled(!this.snapshot.job.running)
              .onClick(() => this.onPickLocalSileoDeb())
          }
        }
        .width('100%')
        .padding(16)
        .backgroundColor($r('app.color.card_background'))
        .borderRadius(18)
        .border({ width: 0.5, color: $r('app.color.border_subtle') })
      }
      .width('100%')
    }
  }

  @Builder
  private vmComponentsCard() {
    if (this.snapshot) {
      Column({ space: 6 }) {
        SectionHeader({
          title: $r('app.string.vm_section_firmware_components'),
          trailing: this.activeVm().name
        })

        Column() {
          EnvGridCell({
            title: $r('app.string.comp_ioscache_title'),
            detail: !this.isActiveVmInstalled()
              ? '未安装'
              : ((this.snapshot.device.hasIoscache && this.snapshot.ioscacheSoReady)
                ? `ioscache · v${this.snapshot.device.versionCode}`
                : (this.snapshot.device.hasIoscache
                  ? $r('app.string.comp_ioscache_pending')
                  : $r('app.string.comp_ioscache_not_installed'))),
            ok: this.isActiveVmInstalled() && this.snapshot.device.hasIoscache && this.snapshot.ioscacheSoReady,
            actionLabel: $r('app.string.comp_ioscache_btn'),
            canUpdate: this.snapshot.device.connected && this.snapshot.signingReady && !this.snapshot.job.running,
            onUpdate: () => this.onPickIpswAndUpdateComponent('ioscache')
          })
          Divider().strokeWidth(0.5).color($r('app.color.border_subtle')).margin({ left: 60, right: 14 })
          EnvGridCell({
            title: $r('app.string.comp_iossystm_title'),
            detail: !this.isActiveVmInstalled()
              ? '未安装'
              : (this.snapshot.device.hasIossystm ? $r('app.string.comp_iossystm_installed') : $r('app.string.comp_iossystm_not_installed')),
            ok: this.isActiveVmInstalled() && this.snapshot.device.hasIossystm === true,
            actionLabel: $r('app.string.comp_iossystm_btn'),
            canUpdate: this.snapshot.device.connected && this.snapshot.signingReady && !this.snapshot.job.running,
            onUpdate: () => this.onPickIpswAndUpdateComponent('iossystm')
          })
          Divider().strokeWidth(0.5).color($r('app.color.border_subtle')).margin({ left: 60, right: 14 })
          EnvGridCell({
            title: $r('app.string.comp_sysapps_title'),
            detail: !this.isActiveVmInstalled() ? '未安装' : 'sysapps · /Applications',
            ok: this.isActiveVmInstalled() && this.snapshot.device.hasIossystm === true,
            actionLabel: $r('app.string.comp_sysapps_btn'),
            canUpdate: this.snapshot.device.connected && this.snapshot.signingReady && !this.snapshot.job.running,
            onUpdate: () => this.onPickIpswAndUpdateComponent('sysapps')
          })
          Divider().strokeWidth(0.5).color($r('app.color.border_subtle')).margin({ left: 60, right: 14 })
          EnvGridCell({
            title: $r('app.string.comp_fonts_title'),
            detail: !this.isActiveVmInstalled() ? '未安装' : $r('app.string.comp_fonts_detail'),
            ok: this.isActiveVmInstalled() && this.snapshot.ioscacheSoReady,
            actionLabel: $r('app.string.comp_fonts_btn'),
            canUpdate: this.snapshot.device.connected && this.snapshot.signingReady && !this.snapshot.job.running,
            onUpdate: () => this.onPickIpswAndUpdateComponent('fonts')
          })
          Divider().strokeWidth(0.5).color($r('app.color.border_subtle')).margin({ left: 60, right: 14 })
          EnvGridCell({
            title: $r('app.string.comp_rootfs_title'),
            detail: $r('app.string.comp_rootfs_desc'),
            ok: this.isActiveVmInstalled() && this.snapshot.device.hasIossystm === true,
            actionLabel: $r('app.string.comp_rootfs_btn'),
            canUpdate: this.snapshot.device.connected && this.snapshot.signingReady && !this.snapshot.job.running,
            onUpdate: () => this.onOpenRootfsTreePicker()
          })
        }
        .width('100%')
        .backgroundColor($r('app.color.card_background'))
        .borderRadius(18)
        .border({ width: 0.5, color: $r('app.color.border_subtle') })
      }
      .width('100%')
    }
  }

  @Builder
  private globalRuntimeCard() {
    if (this.snapshot) {
      Column({ space: 6 }) {
        SectionHeader({
          title: $r('app.string.vm_section_global_runtime'),
          trailing: this.snapshot.bundledVersionCode > 0
            ? this.tr($r('app.string.comp_template_version'), this.snapshot.bundledVersionCode)
            : $r('app.string.vm_global_runtime_hint')
        })

        Column() {
          EnvGridCell({
            title: $r('app.string.comp_app_title'),
            detail: this.snapshot.device.hasLauncher ? `app · v${this.snapshot.device.versionCode}` : $r('app.string.comp_app_not_installed'),
            ok: this.snapshot.device.hasLauncher,
            actionLabel: $r('app.string.comp_app_btn'),
            canUpdate: this.snapshot.device.connected && this.snapshot.signingReady && !this.snapshot.job.running,
            onUpdate: () => this.onUpdateSingleComponent('app')
          })
          Divider().strokeWidth(0.5).color($r('app.color.border_subtle')).margin({ left: 60, right: 14 })
          EnvGridCell({
            title: $r('app.string.comp_runtime_title'),
            detail: this.snapshot.device.hasRuntime ? `hmruntime · v${this.snapshot.device.versionCode}` : $r('app.string.comp_runtime_not_installed'),
            ok: this.snapshot.device.hasRuntime,
            actionLabel: $r('app.string.comp_runtime_btn'),
            canUpdate: this.snapshot.device.connected && this.snapshot.signingReady && !this.snapshot.job.running,
            onUpdate: () => this.onUpdateSingleComponent('runtime')
          })
        }
        .width('100%')
        .backgroundColor($r('app.color.card_background'))
        .borderRadius(18)
        .border({ width: 0.5, color: $r('app.color.border_subtle') })
      }
      .width('100%')
    }
  }

  @Builder
  private ipswImportCard() {
    this.standardIpswImportCard()
  }

  @Builder
  private standardIpswImportCard() {
    Column({ space: 6 }) {
      if (this.isDownloadingOtherIpsw()) {
        IpswOtherDownloadBanner({
          dlSnap: this.dlSnap,
          onPause: () => ipswDownloader.pause(),
          onResume: () => { ipswDownloader.resume().catch(() => {}); },
          onCancel: () => { ipswDownloader.cancel().catch(() => {}); }
        })
      }

      SectionHeader({ title: `${this.activeVmOsName()} 系统固件` })

      Column({ space: 12 }) {
        Column({ space: 4 }) {
          Row({ space: 8 }) {
            Text(formatIpswTitle(this.selectedIpsw))
              .fontSize(15)
              .fontWeight(FontWeight.Medium)
              .fontColor($r('app.color.text_primary'))
              .layoutWeight(1)
              .maxLines(1)
              .textOverflow({ overflow: TextOverflow.Ellipsis })

            Button('切换版本')
              .height(26)
              .fontSize(12)
              .fontColor($r('sys.color.ohos_id_color_emphasize'))
              .backgroundColor($r('app.color.inset_background'))
              .borderRadius(8)
              .padding({ left: 10, right: 10 })
              .enabled(!this.isCriticalJobLocked())
              .onClick(() => this.openIpswPicker())
          }
          .width('100%')

          Row({ space: 6 }) {
            Text(extractIpswFilename(this.selectedIpsw.url))
              .fontSize(12)
              .fontColor($r('app.color.text_secondary'))
              .maxLines(1)
              .textOverflow({ overflow: TextOverflow.Ellipsis })
              .layoutWeight(1)
            if (this.selectedIpsw.filesize > 0) {
              Text(formatIpswSize(this.selectedIpsw.filesize))
                .fontSize(11.5)
                .fontColor($r('app.color.text_secondary'))
            }
          }
          .width('100%')
        }
        .width('100%')
        .bindSheet(this.ipswPickerVisible, this.ipswPickerSheet(), {
          height: SheetSize.LARGE,
          showClose: true,
          onDisappear: () => {
            this.ipswPickerVisible = false;
          }
        })

        if (this.isDownloadingSelectedIpsw()) {
          IpswDownloadProgressCard({
            dlSnap: this.dlSnap,
            installEnabled: this.snapshot !== undefined && this.snapshot.device.connected &&
              this.snapshot.signingReady && !this.snapshot.job.running,
            isInstalled: this.isActiveVmInstalled(),
            onPause: () => ipswDownloader.pause(),
            onResume: () => { ipswDownloader.resume().catch(() => {}); },
            onCancel: () => { ipswDownloader.cancel().catch(() => {}); },
            onInstall: () => this.onInstallDownloadedIpsw(),
            onDelete: () => {
              this.getUIContext().showAlertDialog({
                title: '删除已下载固件',
                message: `确定删除 ${this.dlSnap.fileName} 吗？删除后不会影响已安装的模拟器。`,
                primaryButton: {
                  value: '取消',
                  action: () => {}
                },
                secondaryButton: {
                  value: '删除',
                  fontColor: '#DC2626',
                  action: () => {
                    ipswDownloader.deleteCompleted();
                    this.showToast('已删除固件文件');
                  }
                }
              });
            }
          })
        } else {
          IpswDownloadStartControls({
            connections: this.dlSnap.connections,
            startEnabled: !this.isCriticalJobLocked() && !this.isOtherDownloadBusy(),
            otherBusy: this.isOtherDownloadBusy(),
            otherFileName: this.dlSnap.fileName,
            otherProgress: this.dlSnap.progress,
            onSelectConnections: (cnt: number) => this.onSetDownloadConnections(cnt),
            onStart: () => this.onStartBuiltInDownload()
          })
        }

        // Secondary row: keep user's manual download / copy link / local picker entry points
        Row({ space: 8 }) {
          Button() {
            Row({ space: 4 }) {
              SymbolGlyph($r('sys.symbol.arrow_down_circle'))
                .fontSize(14)
                .fontColor([$r('app.color.text_primary')])
              Text('外部下载')
                .fontSize(12.5)
                .fontColor($r('app.color.text_primary'))
            }
          }
            .layoutWeight(1)
            .height(36)
            .borderRadius(10)
            .backgroundColor($r('app.color.inset_background'))
            .enabled(!this.isCriticalJobLocked())
            .onClick(() => this.onOpenIpswDownload())

          Button() {
            Row({ space: 4 }) {
              SymbolGlyph($r('sys.symbol.link'))
                .fontSize(14)
                .fontColor([$r('app.color.text_primary')])
              Text($r('app.string.ipsw_btn_copy_link'))
                .fontSize(12.5)
                .fontColor($r('app.color.text_primary'))
            }
          }
            .layoutWeight(1)
            .height(36)
            .borderRadius(10)
            .backgroundColor($r('app.color.inset_background'))
            .enabled(!this.isCriticalJobLocked())
            .onClick(() => this.onCopyIpswUrl())

          Button() {
            Row({ space: 4 }) {
              SymbolGlyph($r('sys.symbol.folder_fill'))
                .fontSize(14)
                .fontColor([$r('app.color.text_primary')])
              Text('本地 .ipsw')
                .fontSize(12.5)
                .fontColor($r('app.color.text_primary'))
            }
          }
            .layoutWeight(1)
            .height(36)
            .borderRadius(10)
            .backgroundColor($r('app.color.inset_background'))
            .enabled(this.snapshot !== undefined && this.snapshot.device.connected && this.snapshot.signingReady && !this.snapshot.job.running)
            .onClick(() => this.onPickAndImportIpsw())
        }
        .width('100%')
      }
      .width('100%')
      .padding(16)
      .backgroundColor($r('app.color.card_background'))
      .borderRadius(20)
    }
    .width('100%')
  }

  @Builder
  private ipswPickerSheet() {
    Column({ space: 12 }) {
      Text('选择系统镜像')
        .fontSize(19)
        .fontWeight(FontWeight.Bold)
        .fontColor($r('app.color.text_primary'))
        .width('100%')
        .padding({ right: 44, top: 4 })

      Scroll() {
        Row({ space: 8 }) {
          ForEach(IPSW_DEVICE_PRESETS, (preset: IpswDevicePreset) => {
            Column({ space: 1 }) {
              Text(preset.label)
                .fontSize(12.5)
                .fontWeight(FontWeight.Medium)
                .fontColor(this.ipswDeviceId === preset.identifier ? '#FFFFFF' : $r('app.color.text_primary'))
              Text(preset.rangeHint)
                .fontSize(10.5)
                .fontColor(this.ipswDeviceId === preset.identifier ? '#E6FFFFFF' : $r('app.color.text_secondary'))
            }
            .padding({ left: 12, right: 12, top: 6, bottom: 6 })
            .borderRadius(11)
            .backgroundColor(
              this.ipswDeviceId === preset.identifier
                ? $r('sys.color.ohos_id_color_emphasize')
                : $r('app.color.inset_background')
            )
            .onClick(() => this.loadIpswCatalog(preset.identifier, false))
          }, (preset: IpswDevicePreset) => preset.identifier)
        }
      }
      .scrollable(ScrollDirection.Horizontal)
      .scrollBar(BarState.Off)
      .width('100%')

      if (this.ipswLoading) {
        Column({ space: 8 }) {
          LoadingProgress()
            .width(32)
            .height(32)
            .color($r('sys.color.ohos_id_color_emphasize'))
          Text('正在获取可用镜像列表...')
            .fontSize(13)
            .fontColor($r('app.color.text_secondary'))
        }
        .width('100%')
        .layoutWeight(1)
        .justifyContent(FlexAlign.Center)
      } else if (this.ipswList.length === 0) {
        Column({ space: 8 }) {
          Text(this.ipswError ? `获取失败：${this.ipswError}` : '暂无可用镜像')
            .fontSize(13)
            .fontColor($r('app.color.text_secondary'))
            .textAlign(TextAlign.Center)
          Button('重试')
            .height(34)
            .fontSize(13)
            .onClick(() => this.loadIpswCatalog(this.ipswDeviceId, true))
        }
        .width('100%')
        .layoutWeight(1)
        .justifyContent(FlexAlign.Center)
      } else {
        Row({ space: 6 }) {
          Text(`共 ${this.ipswList.length} 个版本 · ${this.ipswFromNetwork ? '实时列表' : '离线缓存'}`)
            .fontSize(11.5)
            .fontColor($r('app.color.text_secondary'))
          if (this.ipswError && !this.ipswFromNetwork) {
            Text('(网络异常，已回退)')
              .fontSize(11)
              .fontColor('#D97706')
          }
          Blank()
          Button('刷新')
            .height(26)
            .fontSize(11.5)
            .fontColor($r('app.color.text_primary'))
            .backgroundColor($r('app.color.inset_background'))
            .borderRadius(8)
            .padding({ left: 10, right: 10 })
            .enabled(!this.ipswLoading)
            .onClick(() => this.loadIpswCatalog(this.ipswDeviceId, true))
        }
        .width('100%')
        .alignItems(VerticalAlign.Center)

        List({ space: 6 }) {
          ForEach(this.ipswList, (item: IpswFirmwareItem) => {
            ListItem() {
              Row({ space: 10 }) {
                Column({ space: 2 }) {
                  Row({ space: 6 }) {
                    Text(`${formatIpswOsName(item.identifier)} ${item.version}`)
                      .fontSize(14.5)
                      .fontWeight(FontWeight.Medium)
                      .fontColor($r('app.color.text_primary'))
                    Text(item.buildId)
                      .fontSize(12)
                      .fontColor($r('app.color.text_secondary'))
                    if (item.verified) {
                      Text('已验证')
                        .fontSize(10.5)
                        .fontColor('#15803D')
                        .backgroundColor('#DCFCE7')
                        .padding({ left: 6, right: 6, top: 1, bottom: 1 })
                        .borderRadius(6)
                    } else if (item.signed) {
                      Text('可签名')
                        .fontSize(10.5)
                        .fontColor('#1D4ED8')
                        .backgroundColor('#DBEAFE')
                        .padding({ left: 6, right: 6, top: 1, bottom: 1 })
                        .borderRadius(6)
                    }
                  }
                  Text([
                    formatIpswSize(item.filesize),
                    item.releaseDate
                  ].filter((s: string) => s.length > 0).join(' · '))
                    .fontSize(11.5)
                    .fontColor($r('app.color.text_secondary'))
                }
                .alignItems(HorizontalAlign.Start)
                .layoutWeight(1)

                if (this.selectedIpsw.identifier === item.identifier && this.selectedIpsw.buildId === item.buildId) {
                  SymbolGlyph($r('sys.symbol.checkmark_circle_fill'))
                    .fontSize(20)
                    .fontColor([$r('sys.color.ohos_id_color_emphasize')])
                }
              }
              .width('100%')
              .padding({ left: 12, right: 12, top: 10, bottom: 10 })
              .borderRadius(12)
              .backgroundColor($r('app.color.inset_background'))
              .onClick(() => this.selectIpswFirmware(item))
            }
          }, (item: IpswFirmwareItem) => `${item.identifier}-${item.buildId}`)
        }
        .width('100%')
        .layoutWeight(1)
        .edgeEffect(EdgeEffect.Spring)
      }

      Button(this.activeVm().osType === 'tvos' ? '选择本地 .ipsw / .aea 镜像' : '选择本地 .ipsw 镜像')
        .width('100%')
        .height(44)
        .fontSize(14.5)
        .fontWeight(FontWeight.Medium)
        .fontColor('#FFFFFF')
        .backgroundColor($r('sys.color.ohos_id_color_emphasize'))
        .borderRadius(12)
        .onClick(() => {
          this.ipswPickerVisible = false;
          this.onPickAndImportIpsw();
        })
    }
    .width('100%')
    .height('100%')
    .padding({ left: 16, right: 16, top: 16, bottom: 20 })
  }

  @Builder
  private featuresCard() {
    if (this.snapshot) {
      Column({ space: 6 }) {
        SectionHeader({
          title: $r('app.string.vm_section_hardware_display'),
          trailing: $r('app.string.features_section_hint')
        })

        Column({ space: 12 }) {
          Row({ space: 12 }) {
            Column() {
              SymbolGlyph(
                this.isTvInstance() ? $r('sys.symbol.aspect_ratio') : this.isActiveVmWatch()
                  ? $r('sys.symbol.watch_fill')
                  : (this.activeVm().osType === 'ipados' ? $r('sys.symbol.pad') : $r('sys.symbol.phone_1'))
              )
                .fontSize(17)
                .fontColor([this.isActiveVmWatch() ? '#0F766E' : '#2563EB'])
            }
            .width(32)
            .height(32)
            .borderRadius(9)
            .backgroundColor(this.isActiveVmWatch() ? '#1A0F766E' : '#1A2563EB')
            .justifyContent(FlexAlign.Center)

            Text($r('app.string.features_device_title'))
              .fontSize(14.5)
              .fontWeight(FontWeight.Medium)
              .fontColor($r('app.color.text_primary'))

            Text(findDevicePreset(this.activeVmDeviceModel()).name)
              .fontSize(13)
              .fontColor($r('app.color.text_secondary'))
              .layoutWeight(1)
              .textAlign(TextAlign.End)
              .maxLines(1)
              .textOverflow({ overflow: TextOverflow.Ellipsis })

            SymbolGlyph($r('sys.symbol.chevron_right'))
              .visibility(this.isTvInstance() ? Visibility.None : Visibility.Visible)
              .fontSize(15)
              .fontColor([$r('app.color.text_secondary')])
          }
          .width('100%')
          .alignItems(VerticalAlign.Center)
          .enabled(!this.isTvInstance())
          .onClick(() => {
            if (!this.featuresSaving && !this.snapshot?.job.running) {
              this.openDevicePicker();
            }
          })

          Divider().color($r('app.color.border_subtle'))

          Row({ space: 12 }) {
            Column() {
              SymbolGlyph($r('sys.symbol.aspect_ratio'))
                .fontSize(17)
                .fontColor(['#0284C7'])
            }
            .width(32)
            .height(32)
            .borderRadius(9)
            .backgroundColor('#1A0284C7')
            .justifyContent(FlexAlign.Center)

            Text($r('app.string.features_display_title'))
              .fontSize(14.5)
              .fontWeight(FontWeight.Medium)
              .fontColor($r('app.color.text_primary'))

            Text(this.displaySettingsSummary())
              .fontSize(13)
              .fontColor($r('app.color.text_secondary'))
              .layoutWeight(1)
              .textAlign(TextAlign.End)
              .maxLines(1)
              .textOverflow({ overflow: TextOverflow.Ellipsis })

            SymbolGlyph($r('sys.symbol.chevron_right'))
              .visibility(this.isTvInstance() ? Visibility.None : Visibility.Visible)
              .fontSize(15)
              .fontColor([$r('app.color.text_secondary')])
          }
          .width('100%')
          .alignItems(VerticalAlign.Center)
          .enabled(!this.isTvInstance())
          .onClick(() => {
            if (!this.featuresSaving && !this.snapshot?.job.running) {
              this.openDisplaySettings();
            }
          })

          if (!this.isActiveVmWatch() && !this.isTvInstance()) {
            Divider().color($r('app.color.border_subtle'))

            Row({ space: 12 }) {
              Column() {
                SymbolGlyph($r('sys.symbol.picture_fill'))
                  .fontSize(17)
                  .fontColor(['#7C3AED'])
              }
              .width(32)
              .height(32)
              .borderRadius(9)
              .backgroundColor('#1A7C3AED')
              .justifyContent(FlexAlign.Center)

              Text($r('app.string.features_wallpaper_title'))
                .fontSize(14.5)
                .fontWeight(FontWeight.Medium)
                .fontColor($r('app.color.text_primary'))
                .layoutWeight(1)

              Toggle({
                type: ToggleType.Switch,
                isOn: this.snapshot.features?.wallpaperEnabled ?? false
              })
                .selectedColor($r('sys.color.ohos_id_color_emphasize'))
                .enabled(!this.featuresSaving && !this.snapshot.job.running)
                .onChange((isOn: boolean) => {
                  this.onToggleFeature('wallpaper', isOn);
                })
            }
            .width('100%')
            .alignItems(VerticalAlign.Center)

            Divider().color($r('app.color.border_subtle'))

            Row({ space: 12 }) {
              Column() {
                SymbolGlyph($r('sys.symbol.square_grid_2x2'))
                  .fontSize(17)
                  .fontColor(['#059669'])
              }
              .width(32)
              .height(32)
              .borderRadius(9)
              .backgroundColor('#1A059669')
              .justifyContent(FlexAlign.Center)

              Text($r('app.string.features_widgets_title'))
                .fontSize(14.5)
                .fontWeight(FontWeight.Medium)
                .fontColor($r('app.color.text_primary'))
                .layoutWeight(1)

              Toggle({
                type: ToggleType.Switch,
                isOn: this.snapshot.features?.widgetsEnabled ?? false
              })
                .selectedColor($r('sys.color.ohos_id_color_emphasize'))
                .enabled(!this.featuresSaving && !this.snapshot.job.running)
                .onChange((isOn: boolean) => {
                  this.onToggleFeature('widgets', isOn);
                })
            }
            .width('100%')
            .alignItems(VerticalAlign.Center)

            Divider().color($r('app.color.border_subtle'))

            Row({ space: 12 }) {
              Column() {
                SymbolGlyph($r('sys.symbol.dot_grid_1x2'))
                  .fontSize(17)
                  .fontColor(['#2563EB'])
              }
              .width(32)
              .height(32)
              .borderRadius(9)
              .backgroundColor('#1A2563EB')
              .justifyContent(FlexAlign.Center)

              Text('悬浮球')
                .fontSize(14.5)
                .fontWeight(FontWeight.Medium)
                .fontColor($r('app.color.text_primary'))
                .layoutWeight(1)

              Toggle({
                type: ToggleType.Switch,
                isOn: this.snapshot.features?.assistiveTouchEnabled ?? true
              })
                .selectedColor($r('sys.color.ohos_id_color_emphasize'))
                .enabled(!this.featuresSaving && !this.snapshot.job.running)
                .onChange((isOn: boolean) => {
                  this.onToggleFeature('assistive', isOn);
                })
            }
            .width('100%')
            .alignItems(VerticalAlign.Center)

            Divider().color($r('app.color.border_subtle'))

            Row({ space: 12 }) {
              Column() {
                SymbolGlyph($r('sys.symbol.lock_open'))
                  .fontSize(17)
                  .fontColor(['#D97706'])
              }
              .width(32)
              .height(32)
              .borderRadius(9)
              .backgroundColor('#1AD97706')
              .justifyContent(FlexAlign.Center)

              Text('越狱环境')
                .fontSize(14.5)
                .fontWeight(FontWeight.Medium)
                .fontColor($r('app.color.text_primary'))
                .layoutWeight(1)

              Text(
                this.snapshot.jailbreak?.sileoEnabled
                  ? $r('app.string.jb_status_enabled')
                  : (this.snapshot.jailbreak?.bootstrapInstalled
                    ? $r('app.string.jb_status_installed')
                    : $r('app.string.jb_status_disabled'))
              )
                .fontSize(12.5)
                .fontColor(
                  this.snapshot.jailbreak?.sileoEnabled
                    ? $r('app.color.status_success')
                    : $r('app.color.text_secondary')
                )

              SymbolGlyph($r('sys.symbol.chevron_right'))
                .fontSize(14)
                .fontColor([$r('app.color.text_secondary')])
            }
            .width('100%')
            .alignItems(VerticalAlign.Center)
            .onClick(() => {
              this.navStack.pushPathByName('jailbreak', null);
            })
          }
        }
        .width('100%')
        .padding(16)
        .backgroundColor($r('app.color.card_background'))
        .borderRadius(20)
      }
      .width('100%')
    }
  }

  @Builder
  private subpageMap(name: string) {
    if (name === 'jailbreak') {
      this.jailbreakSubpage()
    } else if (name === 'display') {
      this.displaySubpage()
    } else if (name === 'deviceModel') {
      this.deviceModelSubpage()
    }
  }

  @Builder
  private jailbreakSubpage() {
    NavDestination() {
      Column({ space: 0 }) {
        // Native-style second-level top bar with top-left back button
        Row({ space: 8 }) {
          Button({ type: ButtonType.Circle, stateEffect: true }) {
            SymbolGlyph($r('sys.symbol.chevron_backward'))
              .fontSize(20)
              .fontColor([$r('app.color.text_primary')])
          }
          .width(38)
          .height(38)
          .backgroundColor($r('app.color.inset_background'))
          .onClick(() => {
            this.navStack.pop();
          })

          Text($r('app.string.jb_section_title'))
            .fontSize(20)
            .fontWeight(FontWeight.Bold)
            .fontColor($r('app.color.text_primary'))
            .layoutWeight(1)
        }
        .width('100%')
        .height(56)
        .padding({ left: 16, right: 16 })
        .alignItems(VerticalAlign.Center)

        Scroll() {
          Column({ space: 12 }) {
            this.jailbreakCard()
          }
          .width('100%')
          .constraintSize({ maxWidth: 960 })
          .padding({ left: 16, right: 16, top: 8, bottom: Math.max(32, this.safeBottom + 20) })
        }
        .layoutWeight(1)
        .width('100%')
        .scrollBar(BarState.Off)
        .align(Alignment.Top)
      }
      .width('100%')
      .height('100%')
      .padding({ top: Math.max(8, this.safeTop) })
      .backgroundColor($r('app.color.page_background'))
    }
    .hideTitleBar(true)
    .backgroundColor($r('app.color.page_background'))
  }

  @Builder
  private activeVmCard() {
    Column() {
      ActiveVmCard({
        vmName: getActiveVm(this.vmRegistry).name,
        osType: getActiveVm(this.vmRegistry).osType,
        subtitle: `${vmOsDisplayName(getActiveVm(this.vmRegistry).osType)} ${getActiveVm(this.vmRegistry).ipswVersion} · ${this.vmRegistry.instances.length} 台`,
        needsInstall: !this.isActiveVmInstalled(),
        onOpenManager: () => {
          this.vmCreateMode = false;
          this.vmManagerVisible = true;
        },
        onLaunch: () => this.onLaunchVm(getActiveVm(this.vmRegistry))
      })
    }
    .width('100%')
    .bindSheet(this.vmManagerVisible, this.vmManagerSheet(), {
      height: SheetSize.LARGE,
      showClose: true,
      onDisappear: () => {
        this.vmManagerVisible = false;
      }
    })
  }

  @Builder
  private vmCreateSheet() {
    Column({ space: 12 }) {
      Text('新建模拟器')
        .fontSize(19)
        .fontWeight(FontWeight.Bold)
        .fontColor($r('app.color.text_primary'))
        .width('100%')
        .padding({ right: 40 })

      Row({ space: 8 }) {
        Button('iPhone')
          .layoutWeight(1)
          .height(38)
          .fontSize(13)
          .fontColor(this.newVmOsType === 'ios' ? '#FFFFFF' : $r('app.color.text_primary'))
          .backgroundColor(
            this.newVmOsType === 'ios'
              ? $r('sys.color.ohos_id_color_emphasize')
              : $r('app.color.inset_background')
          )
          .borderRadius(10)
          .onClick(() => {
            this.newVmOsType = 'ios';
            this.newVmModel = DEFAULT_DEVICE_MODEL;
          })

        Button('iPad')
          .layoutWeight(1)
          .height(38)
          .fontSize(13)
          .fontColor(this.newVmOsType === 'ipados' ? '#FFFFFF' : $r('app.color.text_primary'))
          .backgroundColor(
            this.newVmOsType === 'ipados'
              ? '#4F46E5'
              : $r('app.color.inset_background')
          )
          .borderRadius(10)
          .onClick(() => {
            this.newVmOsType = 'ipados';
            this.newVmModel = 'iPad16,1';
          })

        Button('Watch')
          .layoutWeight(1)
          .height(38)
          .fontSize(13)
          .fontColor(this.newVmOsType === 'watch' ? '#FFFFFF' : $r('app.color.text_primary'))
          .backgroundColor(
            this.newVmOsType === 'watch'
              ? '#0F766E'
              : $r('app.color.inset_background')
          )
          .borderRadius(10)
          .onClick(() => {
            this.newVmOsType = 'watch';
            this.newVmModel = 'Watch7,1';
          })
      }
      .width('100%')

      Row({ space: 8 }) {
        ForEach(['tvos', 'homeview'] as VmOsType[], (kind: VmOsType) => {
          Button(kind === 'tvos' ? 'Apple TV 4K（实验性）' : 'HomeView（实验性）')
            .layoutWeight(1)
            .height(38)
            .fontSize(13)
            .fontColor(this.newVmOsType === kind ? '#FFFFFF' : $r('app.color.text_primary'))
            .backgroundColor(this.newVmOsType === kind ? '#365799' : $r('app.color.inset_background'))
            .borderRadius(10)
            .onClick(() => {
              this.newVmOsType = kind;
              this.newVmModel = kind === 'tvos' ? 'AppleTV14,1' : 'HomeAccessory17,1';
            })
        })
      }
      .width('100%')

      TextInput({
        placeholder: `实例名称（默认：${findDevicePreset(this.newVmModel).name}）`,
        text: this.newVmName
      })
        .height(42)
        .borderRadius(10)
        .backgroundColor($r('app.color.inset_background'))
        .onChange((v: string) => {
          this.newVmName = v;
        })

      List({ space: 6 }) {
        ForEach(this.newVmModelOptions(), (preset: DevicePreset) => {
          ListItem() {
            Row({ space: 8 }) {
              Column({ space: 1 }) {
                Text(preset.name)
                  .fontSize(13.5)
                  .fontWeight(FontWeight.Medium)
                  .fontColor($r('app.color.text_primary'))
                Text(`${preset.model} · ${preset.width}×${preset.height}`)
                  .fontSize(11.5)
                  .fontColor($r('app.color.text_secondary'))
              }
              .alignItems(HorizontalAlign.Start)
              .layoutWeight(1)

              if (this.newVmModel === preset.model) {
                SymbolGlyph($r('sys.symbol.checkmark_circle_fill'))
                  .fontSize(18)
                  .fontColor([$r('sys.color.ohos_id_color_emphasize')])
              }
            }
            .width('100%')
            .padding({ left: 12, right: 12, top: 8, bottom: 8 })
            .borderRadius(10)
            .backgroundColor($r('app.color.inset_background'))
            .onClick(() => {
              this.newVmModel = preset.model;
            })
          }
        }, (preset: DevicePreset) => preset.model)
      }
      .width('100%')
      .layoutWeight(1)

      Button('创建')
        .width('100%')
        .height(44)
        .fontSize(15)
        .fontWeight(FontWeight.Medium)
        .fontColor('#FFFFFF')
        .backgroundColor($r('sys.color.ohos_id_color_emphasize'))
        .borderRadius(12)
        .onClick(() => this.onCreateVm())
    }
    .width('100%')
    .height('100%')
    .padding({ left: 16, right: 16, top: 18, bottom: 20 })
  }

  @Builder
  private vmManagerSheet() {
    Column({ space: 12 }) {
      Text('模拟器实例')
        .fontSize(19)
        .fontWeight(FontWeight.Bold)
        .fontColor($r('app.color.text_primary'))
        .width('100%')
        .padding({ right: 40 })

      List({ space: 8 }) {
        ForEach(orderedVmInstances(this.vmRegistry), (vm: VmInstance) => {
          ListItem() {
            Column({ space: 8 }) {
              Row({ space: 10 }) {
                Column() {
                  SymbolGlyph(
                    isTvGuest(vm.osType) ? $r('sys.symbol.aspect_ratio') : vm.osType === 'watch'
                      ? $r('sys.symbol.watch_fill')
                      : (vm.osType === 'ipados' ? $r('sys.symbol.pad') : $r('sys.symbol.phone_1'))
                  )
                    .fontSize(18)
                    .fontColor(['#FFFFFF'])
                }
                .width(36)
                .height(36)
                .borderRadius(10)
                .backgroundColor(vm.osType === 'watch' ? '#0F766E' : $r('sys.color.ohos_id_color_emphasize'))
                .justifyContent(FlexAlign.Center)

                Column({ space: 2 }) {
                  Row({ space: 6 }) {
                    Text(vm.name)
                      .fontSize(14.5)
                      .fontWeight(FontWeight.Medium)
                      .fontColor($r('app.color.text_primary'))
                    if (vm.id === this.vmRegistry.activeId ? !this.isActiveVmInstalled() : !vm.installed) {
                      Text('待安装')
                        .fontSize(10.5)
                        .fontColor('#B45309')
                        .backgroundColor('#FEF3C7')
                        .padding({ left: 6, right: 6, top: 1, bottom: 1 })
                        .borderRadius(6)
                    }
                  }
                  Text(vm.ipswBuild.length > 0
                    ? `${vmOsDisplayName(vm.osType)} ${vm.ipswVersion} (${vm.ipswBuild}) · ${vm.deviceModel}`
                    : `${vmOsDisplayName(vm.osType)} · ${vm.deviceModel}`)
                    .fontSize(11.5)
                    .fontColor($r('app.color.text_secondary'))
                  Text(vmRootLabel(vm))
                    .fontSize(10.5)
                    .fontFamily('monospace')
                    .fontColor($r('app.color.text_secondary'))
                }
                .alignItems(HorizontalAlign.Start)
                .layoutWeight(1)

                if (this.vmRegistry.activeId === vm.id) {
                  SymbolGlyph($r('sys.symbol.checkmark_circle_fill'))
                    .fontSize(20)
                    .fontColor([$r('sys.color.ohos_id_color_emphasize')])
                }
              }
              .width('100%')

              if (this.renamingVmId === vm.id) {
                Row({ space: 8 }) {
                  TextInput({ placeholder: '输入新设备名', text: this.renamingVmDraft })
                    .layoutWeight(1)
                    .height(34)
                    .fontSize(13)
                    .borderRadius(9)
                    .backgroundColor($r('app.color.card_background'))
                    .onChange((v: string) => {
                      this.renamingVmDraft = v;
                    })
                  Button('保存')
                    .height(34)
                    .fontSize(12)
                    .fontColor('#FFFFFF')
                    .backgroundColor($r('sys.color.ohos_id_color_emphasize'))
                    .borderRadius(9)
                    .padding({ left: 12, right: 12 })
                    .onClick(() => this.onCommitRenameVm(vm))
                  Button('取消')
                    .height(34)
                    .fontSize(12)
                    .fontColor($r('app.color.text_secondary'))
                    .backgroundColor($r('app.color.card_background'))
                    .borderRadius(9)
                    .padding({ left: 10, right: 10 })
                    .onClick(() => {
                      this.renamingVmId = '';
                      this.renamingVmDraft = '';
                    })
                }
                .width('100%')
              }

              Row({ space: 8 }) {
                Button('重命名')
                  .height(30)
                  .fontSize(12)
                  .fontColor($r('app.color.text_primary'))
                  .backgroundColor($r('app.color.card_background'))
                  .borderRadius(9)
                  .padding({ left: 10, right: 10 })
                  .onClick(() => {
                    this.renamingVmId = vm.id;
                    this.renamingVmDraft = vm.name;
                  })

                Button('添加到桌面')
                  .height(30)
                  .fontSize(12)
                  .fontColor($r('sys.color.ohos_id_color_emphasize'))
                  .backgroundColor($r('app.color.card_background'))
                  .borderRadius(9)
                  .padding({ left: 10, right: 10 })
                  .enabled(this.shortcutBusyId.length === 0)
                  .onClick(() => this.addVmToHomeScreen(vm))

                Blank()

                if (this.vmRegistry.instances.length > 1) {
                  Button('删除')
                    .height(30)
                    .fontSize(12)
                    .fontColor('#DC2626')
                    .backgroundColor($r('app.color.card_background'))
                    .borderRadius(9)
                    .padding({ left: 10, right: 10 })
                    .onClick(() => {
                      this.getUIContext().showAlertDialog({
                        title: '删除虚拟机实例',
                        message: `确定要删除“${vm.name}”吗？该实例的数据与已安装应用将被永久移除，且无法恢复。`,
                        autoCancel: true,
                        alignment: DialogAlignment.Center,
                        primaryButton: {
                          value: '取消',
                          fontColor: '#666666',
                          action: () => {}
                        },
                        secondaryButton: {
                          value: '删除',
                          fontColor: '#DC2626',
                          action: () => {
                            this.onRemoveVm(vm);
                          }
                        }
                      });
                    })
                }
              }
              .width('100%')
            }
            .width('100%')
            .padding(12)
            .borderRadius(14)
            .backgroundColor($r('app.color.inset_background'))
            .onClick(() => this.onSelectVm(vm))
          }
        }, (vm: VmInstance) => vm.id)
      }
      .width('100%')
      .layoutWeight(1)
      .edgeEffect(EdgeEffect.Spring)

      Button('+ 新建模拟器')
        .width('100%')
        .height(44)
        .fontSize(14.5)
        .fontWeight(FontWeight.Medium)
        .fontColor('#FFFFFF')
        .backgroundColor($r('sys.color.ohos_id_color_emphasize'))
        .borderRadius(12)
        .onClick(() => {
          this.vmCreateMode = true;
        })
        .bindSheet(this.vmCreateMode, this.vmCreateSheet(), {
          height: SheetSize.MEDIUM,
          showClose: true,
          onDisappear: () => {
            this.vmCreateMode = false;
          }
        })
    }
    .width('100%')
    .height('100%')
    .padding({ left: 16, right: 16, top: 18, bottom: 20 })
  }

  @Builder
  private factoryResetCard() {
    if (this.snapshot) {
      Column({ space: 6 }) {
        SectionHeader({
          title: $r('app.string.settings_section_danger'),
          trailing: this.activeVm().name
        })

        Column({ space: 10 }) {
          Text(
            this.isActiveVmInstalled()
              ? `仅重置当前实例「${this.activeVm().name}」（${this.activeVmOsName()} ${this.activeVm().ipswVersion}）的用户数据与缓存，不影响其他模拟器实例。`
              : `当前实例「${this.activeVm().name}」尚未安装系统镜像，无需恢复出厂设置。`
          )
            .fontSize(12.5)
            .lineHeight(18)
            .fontColor($r('app.color.text_secondary'))
            .width('100%')

          Button() {
            Row({ space: 6 }) {
              SymbolGlyph($r('sys.symbol.arrow_counterclockwise'))
                .fontSize(15)
                .fontColor([$r('app.color.status_danger')])
              Text(`恢复「${this.activeVm().name}」出厂设置`)
                .fontSize(14)
                .fontWeight(FontWeight.Medium)
                .fontColor($r('app.color.status_danger'))
            }
          }
            .width('100%')
            .height(42)
            .borderRadius(12)
            .backgroundColor($r('app.color.danger_soft'))
            .enabled(this.isActiveVmInstalled() && this.snapshot.device.connected && !this.snapshot.job.running)
            .opacity((this.isActiveVmInstalled() && this.snapshot.device.connected && !this.snapshot.job.running) ? 1 : 0.45)
            .onClick(() => this.onConfirmFactoryReset())
        }
        .width('100%')
        .padding(16)
        .backgroundColor($r('app.color.card_background'))
        .borderRadius(18)
        .border({ width: 0.8, color: $r('app.color.danger_soft') })
      }
      .width('100%')
    }
  }

  @Builder
  private envTab() {
    Column({ space: 16 }) {
      this.activeVmCard()
      this.setupChecklistBanner()
      if (!this.isActiveVmInstalled()) {
        this.ipswImportCard()
      }
      // 1. Hardware & Display (per-VM)
      this.featuresCard()
      // 2. System Firmware & Components (per-VM)
      if (this.isActiveVmInstalled()) {
        this.ipswImportCard()
      }
      this.vmComponentsCard()
      // 3. Global Runtime (shared across all VMs)
      this.globalRuntimeCard()
      this.factoryResetCard()
    }
    .width('100%')
  }

  @Builder
  private settingsTab() {
    if (this.snapshot) {
      Column({ space: 16 }) {
        // 1. Wireless debugging connection
        Column({ space: 6 }) {
          SectionHeader({ title: $r('app.string.settings_section_hdc') })

          Column({ space: 10 }) {
            Row({ space: 8 }) {
              TextInput({ placeholder: $r('app.string.settings_hdc_placeholder'), text: this.hdcAddrInput })
                .layoutWeight(1)
                .height(40)
                .fontSize(14)
                .fontColor($r('app.color.text_primary'))
                .placeholderColor($r('app.color.text_secondary'))
                .backgroundColor($r('app.color.inset_background'))
                .borderRadius(11)
                .onChange((val: string) => {
                  this.hdcAddrInput = val;
                })
              Button(this.connecting ? $r('app.string.common_connecting') : $r('app.string.settings_hdc_reconnect'))
                .height(40)
                .fontSize(13.5)
                .fontWeight(FontWeight.Medium)
                .borderRadius(11)
                .padding({ left: 16, right: 16 })
                .backgroundColor($r('sys.color.ohos_id_color_emphasize'))
                .fontColor('#FFFFFF')
                .enabled(!this.connecting)
                .onClick(() => this.onConnectHdc())
            }
            .width('100%')

            Divider().color($r('app.color.border_subtle'))

            CheckItemRow({
              title: $r('app.string.settings_device_title'),
              detail: this.tr(
                $r('app.string.settings_device_detail'),
                this.snapshot.device.model || this.tr($r('app.string.settings_device_unknown')),
                this.fmtBytes(this.snapshot.device.freeBytes)
              ),
              ok: this.snapshot.device.connected
            })
            Divider().color($r('app.color.border_subtle'))
            CheckItemRow({
              title: $r('app.string.check_udid_title'),
              detail: this.snapshot.device.udid || $r('app.string.common_not_fetched'),
              ok: this.snapshot.device.udid.length > 0
            })
          }
          .width('100%')
          .padding(16)
          .backgroundColor($r('app.color.card_background'))
          .borderRadius(18)
          .border({ width: 0.5, color: $r('app.color.border_subtle') })
        }
        .width('100%')

        // 2. Developer signing
        Column({ space: 6 }) {
          SectionHeader({ title: $r('app.string.settings_section_signing') })

          Column({ space: 10 }) {
            CheckItemRow({
              title: $r('app.string.check_cert_title'),
              detail: this.formatSigningSummary(this.snapshot.signingSummary),
              ok: this.snapshot.signingReady
            })
            if (this.snapshot.huaweiAuth.authenticated) {
              Divider().color($r('app.color.border_subtle'))
              CheckItemRow({
                title: $r('app.string.check_huawei_account_title'),
                detail: this.tr(
                  this.snapshot.huaweiAuth.realName
                    ? $r('app.string.huawei_account_verified')
                    : $r('app.string.huawei_account_unverified'),
                  this.snapshot.huaweiAuth.userName
                ),
                ok: true
              })
            }
            Button(this.snapshot.signingReady ? $r('app.string.btn_refresh_cert') : $r('app.string.btn_sign_in_huawei'))
              .width('100%')
              .height(40)
              .fontSize(14)
              .fontWeight(FontWeight.Medium)
              .borderRadius(11)
              .backgroundColor($r('app.color.inset_background'))
              .fontColor($r('sys.color.ohos_id_color_emphasize'))
              .enabled(this.snapshot.device.connected && !this.snapshot.job.running)
              .onClick(() => this.onStartHuaweiSign())
          }
          .width('100%')
          .padding(16)
          .backgroundColor($r('app.color.card_background'))
          .borderRadius(18)
          .border({ width: 0.5, color: $r('app.color.border_subtle') })
        }
        .width('100%')

        // 3. Language (LocalizationKit i18n.System.setAppPreferredLanguage)
        Column({ space: 6 }) {
          SectionHeader({ title: $r('app.string.settings_section_language') })

          Row({ space: 8 }) {
            Button($r('app.string.settings_lang_system'))
              .layoutWeight(1)
              .height(36)
              .fontSize(13)
              .fontWeight(this.appLanguageMode === 'default' ? FontWeight.Medium : FontWeight.Normal)
              .borderRadius(10)
              .backgroundColor(this.appLanguageMode === 'default'
                ? $r('sys.color.ohos_id_color_emphasize')
                : $r('app.color.inset_background'))
              .fontColor(this.appLanguageMode === 'default' ? '#FFFFFF' : $r('app.color.text_primary'))
              .onClick(() => this.onSelectLanguage('default'))

            Button($r('app.string.settings_lang_zh'))
              .layoutWeight(1)
              .height(36)
              .fontSize(13)
              .fontWeight(this.appLanguageMode === 'zh-Hans' ? FontWeight.Medium : FontWeight.Normal)
              .borderRadius(10)
              .backgroundColor(this.appLanguageMode === 'zh-Hans'
                ? $r('sys.color.ohos_id_color_emphasize')
                : $r('app.color.inset_background'))
              .fontColor(this.appLanguageMode === 'zh-Hans' ? '#FFFFFF' : $r('app.color.text_primary'))
              .onClick(() => this.onSelectLanguage('zh-Hans'))

            Button($r('app.string.settings_lang_en'))
              .layoutWeight(1)
              .height(36)
              .fontSize(13)
              .fontWeight(this.appLanguageMode === 'en-US' ? FontWeight.Medium : FontWeight.Normal)
              .borderRadius(10)
              .backgroundColor(this.appLanguageMode === 'en-US'
                ? $r('sys.color.ohos_id_color_emphasize')
                : $r('app.color.inset_background'))
              .fontColor(this.appLanguageMode === 'en-US' ? '#FFFFFF' : $r('app.color.text_primary'))
              .onClick(() => this.onSelectLanguage('en-US'))
          }
          .width('100%')
          .padding(12)
          .backgroundColor($r('app.color.card_background'))
          .borderRadius(18)
          .border({ width: 0.5, color: $r('app.color.border_subtle') })
        }
        .width('100%')

        // 4. Diagnostics & About
        Column({ space: 6 }) {
          SectionHeader({ title: $r('app.string.settings_section_about') })

          Column({ space: 0 }) {
            Row() {
              Text($r('app.string.settings_installer_version'))
                .fontSize(14)
                .fontColor($r('app.color.text_primary'))
              Blank()
              Text(this.installerVersionCode > 0
                ? `v${this.installerVersionName} (${this.installerVersionCode})`
                : `v${this.installerVersionName}`)
                .fontSize(13.5)
                .fontColor($r('app.color.text_secondary'))
            }
            .width('100%')
            .padding({ top: 12, bottom: 12 })

            Divider().color($r('app.color.border_subtle'))

            Row({ space: 12 }) {
              Text($r('app.string.settings_runtime_version_code'))
                .fontSize(14)
                .fontColor($r('app.color.text_primary'))
                .maxLines(1)
              Text(
                `${this.snapshot.device.versionCode > 0 ? this.snapshot.device.versionCode : '-'} / ${this.snapshot.bundledVersionCode > 0 ? this.snapshot.bundledVersionCode : '-'}`
              )
                .fontSize(13)
                .fontFamily('monospace')
                .fontColor($r('app.color.text_secondary'))
                .layoutWeight(1)
                .textAlign(TextAlign.End)
                .maxLines(1)
                .textOverflow({ overflow: TextOverflow.Ellipsis })
            }
            .width('100%')
            .padding({ top: 12, bottom: 12 })

            Divider().color($r('app.color.border_subtle'))

            Row() {
              Text('GitHub')
                .fontSize(14)
                .fontColor($r('app.color.text_primary'))
              Blank()
              Row({ space: 4 }) {
                Text(AUTHOR_GITHUB_HANDLE)
                  .fontSize(14)
                  .fontWeight(FontWeight.Medium)
                  .fontColor($r('app.color.link_accent'))
                SymbolGlyph($r('sys.symbol.chevron_right'))
                  .fontSize(12)
                  .fontColor([$r('app.color.text_secondary')])
              }
            }
            .width('100%')
            .padding({ top: 12, bottom: 12 })
            .onClick(() => this.onOpenUrl(AUTHOR_GITHUB_URL))

            Divider().color($r('app.color.border_subtle'))

            Button() {
              Row({ space: 8 }) {
                if (this.exportingLogs) {
                  LoadingProgress()
                    .width(15)
                    .height(15)
                    .color($r('sys.color.ohos_id_color_emphasize'))
                } else {
                  SymbolGlyph($r('sys.symbol.share'))
                    .fontSize(15)
                    .fontColor([$r('sys.color.ohos_id_color_emphasize')])
                }
                Text(this.exportingLogs
                  ? $r('app.string.settings_export_logs_busy')
                  : $r('app.string.settings_export_logs_btn'))
                  .fontSize(14)
                  .fontWeight(FontWeight.Medium)
                  .fontColor($r('sys.color.ohos_id_color_emphasize'))
              }
            }
              .width('100%')
              .height(40)
              .margin({ top: 12, bottom: 6 })
              .borderRadius(11)
              .backgroundColor($r('app.color.inset_background'))
              .enabled(!this.exportingLogs)
              .onClick(() => this.onExportAndShareLogs())
          }
          .width('100%')
          .padding({ left: 16, right: 16, top: 4, bottom: 10 })
          .backgroundColor($r('app.color.card_background'))
          .borderRadius(18)
          .border({ width: 0.5, color: $r('app.color.border_subtle') })
        }
        .width('100%')
      }
      .width('100%')
    }
  }

  @Builder
  private bottomTabItem(idx: number, label: ResourceStr, icon: Resource, activeIcon: Resource) {
    BottomTabItem({
      active: this.activeTab === idx,
      label: label,
      icon: icon,
      activeIcon: activeIcon,
      onSelect: () => {
        if (!this.isCriticalJobLocked()) {
          this.activeTab = idx;
        } else {
          this.showToast(this.tr($r('app.string.toast_critical_job_switch_tab')));
        }
      }
    })
  }

  private isSplitLayout(): boolean {
    return this.currentBreakpoint === 'md' || this.currentBreakpoint === 'lg';
  }

  private sidebarWidthVp(): number {
    return this.currentBreakpoint === 'lg' ? 248 : 212;
  }

  @Builder
  private sidebarNavItem(idx: number, label: ResourceStr, icon: Resource, activeIcon: Resource) {
    SidebarNavItem({
      active: this.activeTab === idx,
      label: label,
      icon: icon,
      activeIcon: activeIcon,
      onSelect: () => {
        if (!this.isCriticalJobLocked()) {
          this.activeTab = idx;
        } else {
          this.showToast(this.tr($r('app.string.toast_critical_job_switch_tab')));
        }
      }
    })
  }

  @Builder
  private sidebarWizardStepItem(idx: number, label: Resource) {
    SidebarWizardStepItem({
      stepIndex: idx,
      active: this.setupStep === idx,
      label: label,
      onSelect: () => this.tryNavigateSetupStep(idx)
    })
  }

  @Builder
  private splitSidebarPanel() {
    Column({ space: 12 }) {
      // Brand & Title
      Column({ space: 8 }) {
        Text($r('app.string.InstallerAbility_label'))
          .fontSize(20)
          .fontWeight(FontWeight.Bold)
          .fontColor($r('app.color.text_primary'))
          .width('100%')
          .maxLines(1)
          .textOverflow({ overflow: TextOverflow.Ellipsis })

        // Device Connection Badge
        Row({ space: 6 }) {
          Row()
            .width(7)
            .height(7)
            .borderRadius(4)
            .backgroundColor(this.isConnected() ? $r('app.color.status_success') : $r('app.color.status_warning'))
          Text(this.connecting
            ? $r('app.string.common_connecting')
            : (this.isConnected()
              ? (this.snapshot?.device.model || $r('app.string.common_connected'))
              : $r('app.string.common_disconnected')))
            .fontSize(12)
            .fontWeight(FontWeight.Medium)
            .fontColor(this.isConnected() ? $r('app.color.status_success') : $r('app.color.status_warning'))
            .maxLines(1)
            .textOverflow({ overflow: TextOverflow.Ellipsis })
            .layoutWeight(1)
        }
        .width('100%')
        .height(30)
        .padding({ left: 10, right: 10 })
        .backgroundColor($r('app.color.inset_background'))
        .borderRadius(10)
        .onClick(() => {
          if (this.isDailyMode()) {
            this.activeTab = 2;
          } else {
            this.tryNavigateSetupStep(0);
          }
        })
      }
      .width('100%')
      .padding({ left: 4, right: 4, bottom: 6 })

      // Primary Navigation / Wizard Steps
      if (this.isDailyMode()) {
        Column({ space: 4 }) {
          this.sidebarNavItem(0, $r('app.string.tab_apps'), $r('sys.symbol.house'), $r('sys.symbol.house_fill'))
          this.sidebarNavItem(1, $r('app.string.tab_env'), $r('sys.symbol.square_grid_2x2'), $r('sys.symbol.square_grid_2x2'))
          this.sidebarNavItem(2, $r('app.string.tab_settings'), $r('sys.symbol.gearshape'), $r('sys.symbol.gearshape_fill'))
        }
        .width('100%')
      } else {
        Column({ space: 4 }) {
          this.sidebarWizardStepItem(0, $r('app.string.wizard_step_connect'))
          this.sidebarWizardStepItem(1, $r('app.string.wizard_step_sign'))
          this.sidebarWizardStepItem(2, $r('app.string.wizard_step_env'))
        }
        .width('100%')
      }

      Blank()

      // Bottom Task Dock & Primary Action inside sidebar
      if (this.shouldShowTaskDock()) {
        this.globalTaskDock()
      }

      if (this.isDailyMode()) {
        Button({ type: ButtonType.Normal, stateEffect: true }) {
          Row({ space: 8 }) {
            if (this.launchingSimulator) {
              LoadingProgress()
                .width(16)
                .height(16)
                .color(Color.White)
            } else {
              SymbolGlyph($r('sys.symbol.play_fill'))
                .fontSize(17)
                .fontColor([Color.White])
            }
            Text(this.launchingSimulator ? '正在启动...' : '启动模拟器')
              .fontSize(15)
              .fontWeight(FontWeight.Medium)
              .fontColor(Color.White)
          }
        }
        .width('100%')
        .height(44)
        .borderRadius(12)
        .backgroundColor($r('sys.color.ohos_id_color_emphasize'))
        .enabled(!this.launchingSimulator)
        .onClick(() => this.onOpenHarmonios())
      } else {
        Button({ type: ButtonType.Normal, stateEffect: true }) {
          Row({ space: 6 }) {
            if (this.exportingLogs) {
              LoadingProgress()
                .width(14)
                .height(14)
                .color($r('app.color.text_secondary'))
            }
            Text(this.exportingLogs ? $r('app.string.topbar_collecting') : $r('app.string.topbar_logs'))
              .fontSize(13.5)
              .fontWeight(FontWeight.Medium)
              .fontColor($r('app.color.text_secondary'))
          }
        }
        .width('100%')
        .height(40)
        .borderRadius(12)
        .backgroundColor($r('app.color.inset_background'))
        .enabled(!this.exportingLogs)
        .onClick(() => this.onExportAndShareLogs())
      }
    }
    .width(this.sidebarWidthVp())
    .height('100%')
    .padding({
      left: 14,
      right: 14,
      top: Math.max(18, this.safeTop + 12),
      bottom: Math.max(18, this.safeBottom + 12)
    })
    .backgroundColor($r('app.color.card_background'))
    .border({ width: { right: 0.5 }, color: $r('app.color.glass_rim') })
    .bindSheet(this.taskSheetVisible, this.taskDetailSheet(), {
      height: SheetSize.MEDIUM,
      showClose: false,
      dragBar: true,
      blurStyle: BlurStyle.COMPONENT_ULTRA_THICK,
      onDisappear: () => {
        this.taskSheetVisible = false;
      }
    })
  }

  @Builder
  private splitMainLayout() {
    Row({ space: 0 }) {
      this.splitSidebarPanel()

      Column({ space: 0 }) {
        // Right Content Top Bar
        Row({ space: 12 }) {
          Text(this.isDailyMode() ? this.dailyTabTitle() : $r('app.string.InstallerAbility_label'))
            .fontSize(26)
            .fontWeight(FontWeight.Bold)
            .fontColor($r('app.color.text_primary'))
          Blank()

          if (this.isDailyMode() && this.activeTab === 0) {
            Button({ type: ButtonType.Circle, stateEffect: true }) {
              SymbolGlyph($r('sys.symbol.plus'))
                .fontSize(20)
                .fontColor([$r('app.color.text_primary')])
            }
            .width(36)
            .height(36)
            .backgroundColor($r('app.color.inset_background'))
            .enabled(this.snapshot !== undefined && this.snapshot.device.connected && this.snapshot.signingReady && this.snapshot.ioscacheSoReady && !this.isNonIpaJobRunning())
            .onClick(() => this.onPickAndInstallIpa())
          }
        }
        .width('100%')
        .height(Math.max(60, this.safeTop + 56))
        .padding({
          left: this.currentBreakpoint === 'lg' ? 28 : 20,
          right: this.currentBreakpoint === 'lg' ? 28 : 20,
          top: Math.max(8, this.safeTop)
        })
        .alignItems(VerticalAlign.Center)

        // Right Scrollable Detail Canvas (centered with maxWidth for wide 2-in-1 displays)
        Scroll() {
          Column({ space: 16 }) {
            if (this.isDailyMode()) {
              if (this.activeTab === 0) {
                this.appsTab()
              } else if (this.activeTab === 1) {
                this.envTab()
              } else {
                this.settingsTab()
              }
            } else {
              if (this.setupStep === 0) {
                this.wizardConnectStep()
              } else if (this.setupStep === 1) {
                this.wizardSignStep()
              } else {
                this.wizardFirmwareStep()
              }
            }
          }
          .width('100%')
          .constraintSize({ maxWidth: 960 })
          .padding({
            left: this.currentBreakpoint === 'lg' ? 28 : 20,
            right: this.currentBreakpoint === 'lg' ? 28 : 20,
            top: 4,
            bottom: Math.max(28, this.safeBottom + 20)
          })
        }
        .layoutWeight(1)
        .width('100%')
        .scrollBar(BarState.Auto)
        .align(Alignment.Top)
        .bindSheet(this.rootfsTreeSheetVisible, this.rootfsTreePickerSheet(), {
          height: SheetSize.LARGE,
          showClose: false,
          dragBar: true,
          blurStyle: BlurStyle.COMPONENT_ULTRA_THICK,
          onDisappear: () => {
            if (this.rootfsTreeSheetVisible) {
              this.onDismissRootfsTreePicker(true);
            }
          }
        })
      }
      .layoutWeight(1)
      .height('100%')
      .backgroundColor($r('app.color.page_background'))
    }
    .width('100%')
    .height('100%')
    .backgroundColor($r('app.color.page_background'))
    .bindSheet(this.authSheetVisible, this.huaweiAuthSheet(), {
      height: SheetSize.LARGE,
      showClose: false,
      onDisappear: () => {
        if (this.authSheetVisible) {
          cancelHuaweiSign();
          this.authSheetVisible = false;
          this.authUrl = '';
        }
      }
    })
  }

  private dailyTabTitle(): Resource {
    if (this.activeTab === 1) return $r('app.string.tab_env');
    if (this.activeTab === 2) return $r('app.string.tab_settings');
    return $r('app.string.tab_apps');
  }

  build() {
    Navigation(this.navStack) {
      if (this.isSplitLayout()) {
        this.splitMainLayout()
      } else {
        Stack({ alignContent: Alignment.TopStart }) {
      // Layer 1: Full-bleed Scrollable Canvas (scrolls cleanly behind frosted top & bottom bars)
      Scroll() {
        Column({ space: 14 }) {
          if (this.isDailyMode()) {
            if (this.activeTab === 0) {
              this.appsTab()
            } else if (this.activeTab === 1) {
              this.envTab()
            } else {
              this.settingsTab()
            }
          } else {
            if (this.setupStep === 0) {
              this.wizardConnectStep()
            } else if (this.setupStep === 1) {
              this.wizardSignStep()
            } else {
              this.wizardFirmwareStep()
            }
          }
        }
        .width('100%')
        .padding({
          left: 16,
          right: 16,
          top: this.isDailyMode()
            ? Math.max(64, this.safeTop + 60)
            : Math.max(106, this.safeTop + 102),
          bottom: this.isDailyMode()
            ? Math.max(112, this.safeBottom + (this.shouldShowTaskDock() ? 164 : 100))
            : Math.max(40, this.safeBottom + (this.shouldShowTaskDock() ? 96 : 28))
        })
      }
      .width('100%')
      .height('100%')
      .scrollBar(BarState.Off)
      .align(Alignment.Top)
      .bindSheet(this.rootfsTreeSheetVisible, this.rootfsTreePickerSheet(), {
        height: SheetSize.LARGE,
        showClose: false,
        dragBar: true,
        blurStyle: BlurStyle.COMPONENT_ULTRA_THICK,
        onDisappear: () => {
          if (this.rootfsTreeSheetVisible) {
            this.onDismissRootfsTreePicker(true);
          }
        }
      })

      // Layer 2: ClashBox-style Clean Seamless Top Bar (fixed 56vp title row, exact same title position on all tabs)
      Column({ space: 6 }) {
        Row({ space: 10 }) {
          Text(this.isDailyMode() ? this.dailyTabTitle() : $r('app.string.InstallerAbility_label'))
            .fontSize(26)
            .fontWeight(FontWeight.Bold)
            .fontColor($r('app.color.text_primary'))
          Blank()

          if (this.isDailyMode() && this.activeTab === 0) {
            Button({ type: ButtonType.Circle, stateEffect: true }) {
              SymbolGlyph($r('sys.symbol.plus'))
                .fontSize(20)
                .fontColor([$r('app.color.text_primary')])
            }
              .width(36)
              .height(36)
              .backgroundColor($r('app.color.inset_background'))
              .enabled(this.snapshot !== undefined && this.snapshot.device.connected && this.snapshot.signingReady && this.snapshot.ioscacheSoReady && !this.isNonIpaJobRunning())
              .onClick(() => this.onPickAndInstallIpa())
          }

          if (!this.isDailyMode()) {
            Row({ space: 4 }) {
              if (this.exportingLogs) {
                LoadingProgress()
                  .width(12)
                  .height(12)
                  .color($r('app.color.text_secondary'))
              }
              Text(this.exportingLogs ? $r('app.string.topbar_collecting') : $r('app.string.topbar_logs'))
                .fontSize(12)
                .fontWeight(FontWeight.Medium)
                .fontColor($r('app.color.text_secondary'))
            }
            .height(32)
            .padding({ left: 12, right: 12 })
            .backgroundColor($r('app.color.inset_background'))
            .borderRadius(16)
            .enabled(!this.exportingLogs)
            .onClick(() => this.onExportAndShareLogs())
          }

          Row({ space: 6 }) {
            Row()
              .width(7)
              .height(7)
              .borderRadius(4)
              .backgroundColor(this.isConnected() ? $r('app.color.status_success') : $r('app.color.status_warning'))
            Text(this.connecting
              ? $r('app.string.common_connecting')
              : (this.isConnected()
                ? (this.snapshot?.device.model || $r('app.string.common_connected'))
                : $r('app.string.common_disconnected')))
              .fontSize(12)
              .fontWeight(FontWeight.Medium)
              .fontColor(this.isConnected() ? $r('app.color.status_success') : $r('app.color.status_warning'))
              .maxLines(1)
              .textOverflow({ overflow: TextOverflow.Ellipsis })
          }
          .height(32)
          .padding({ left: 11, right: 11 })
          .backgroundColor($r('app.color.inset_background'))
          .borderRadius(16)
          .onClick(() => {
            if (this.isDailyMode()) {
              this.activeTab = 2;
            } else {
              this.tryNavigateSetupStep(0);
            }
          })
        }
        .width('100%')
        .height(56)
        .alignItems(VerticalAlign.Center)

        if (!this.isDailyMode()) {
          Row({ space: 8 }) {
            ForEach([
              $r('app.string.wizard_step_connect'),
              $r('app.string.wizard_step_sign'),
              $r('app.string.wizard_step_env')
            ], (label: Resource, idx: number) => {
              Text(label)
                .fontSize(12.5)
                .fontWeight(this.setupStep === idx ? FontWeight.Medium : FontWeight.Normal)
                .fontColor(this.setupStep === idx
                  ? $r('sys.color.ohos_id_color_text_primary_contrary')
                  : $r('app.color.text_secondary'))
                .textAlign(TextAlign.Center)
                .layoutWeight(1)
                .height(32)
                .backgroundColor(this.setupStep === idx
                  ? $r('sys.color.ohos_id_color_emphasize')
                  : $r('app.color.inset_background'))
                .borderRadius(16)
                .onClick(() => this.tryNavigateSetupStep(idx))
            })
          }
          .width('100%')
          .padding({ bottom: 8 })
        }
      }
      .width('100%')
      .padding({ left: 16, right: 16, top: Math.max(8, this.safeTop) })
      .backgroundColor($r('app.color.page_background'))
      .zIndex(1)
      .bindSheet(this.taskSheetVisible, this.taskDetailSheet(), {
        height: SheetSize.MEDIUM,
        showClose: false,
        dragBar: true,
        blurStyle: BlurStyle.COMPONENT_ULTRA_THICK,
        onDisappear: () => {
          this.taskSheetVisible = false;
        }
      })

      // Layer 3: HarmonyOS 6 Liquid Glass Floating Dock + Companion Circular Launch Button
      Column({ space: 10 }) {
        if (this.shouldShowTaskDock()) {
          this.globalTaskDock()
        }

        if (this.isDailyMode()) {
          Row({ space: 12 }) {
            // Floating Liquid Glass Tab Pill
            Row() {
              this.bottomTabItem(0, $r('app.string.tab_apps'), $r('sys.symbol.house'), $r('sys.symbol.house_fill'))
              this.bottomTabItem(1, $r('app.string.tab_env'), $r('sys.symbol.square_grid_2x2'), $r('sys.symbol.square_grid_2x2'))
              this.bottomTabItem(2, $r('app.string.tab_settings'), $r('sys.symbol.gearshape'), $r('sys.symbol.gearshape_fill'))
            }
            .layoutWeight(1)
            .height(62)
            .padding({ left: 10, right: 10 })
            .borderRadius(31)
            .backgroundEffect({
              radius: 38,
              saturation: 1.3,
              brightness: 1.02,
              color: $r('app.color.float_bar_blur')
            })
            .border({ width: 0.75, color: $r('app.color.glass_rim') })
            .shadow({ radius: 18, offsetY: 6, color: $r('app.color.float_shadow') })

            // Companion Circular Floating Launch Button
            Row() {
              SymbolGlyph($r('sys.symbol.play_fill'))
                .fontSize(25)
                .fontColor([Color.White])
            }
            .width(62)
            .height(62)
            .borderRadius(31)
            .justifyContent(FlexAlign.Center)
            .alignItems(VerticalAlign.Center)
            .backgroundColor($r('sys.color.ohos_id_color_emphasize'))
            .border({ width: 0.75, color: $r('app.color.glass_rim') })
            .shadow({ radius: 18, offsetY: 6, color: $r('app.color.accent_shadow') })
            .onClick(() => this.onOpenHarmonios())
          }
          .width('100%')
          .alignItems(VerticalAlign.Center)
        }
      }
      .width('100%')
      .padding({
        left: 16,
        right: 16,
        bottom: Math.max(14, this.safeBottom + 6)
      })
      .position({ bottom: 0 })
    }
    .width('100%')
    .height('100%')
    .backgroundColor($r('app.color.page_background'))
    .bindSheet(this.authSheetVisible, this.huaweiAuthSheet(), {
      height: SheetSize.LARGE,
      showClose: false,
      onDisappear: () => {
        if (this.authSheetVisible) {
          cancelHuaweiSign();
          this.authSheetVisible = false;
          this.authUrl = '';
        }
      }
    })
      }
    }
    .mode(NavigationMode.Stack)
    .hideTitleBar(true)
    .hideToolBar(true)
    .navDestination(this.subpageMap)
    .width('100%')
    .height('100%')
    .backgroundColor($r('app.color.page_background'))
  }
}
