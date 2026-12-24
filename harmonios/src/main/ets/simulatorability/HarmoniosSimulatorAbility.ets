import { AbilityConstant, Configuration, ConfigurationConstant, UIAbility, Want } from '@kit.AbilityKit';
import { fileIo as fs } from '@kit.CoreFileKit';
import { i18n } from '@kit.LocalizationKit';
import { hilog } from '@kit.PerformanceAnalysisKit';
import { display, window } from '@kit.ArkUI';
import { simulatorHardwareBridge } from '../model/SimulatorHardwareBridge';

const DOMAIN = 0x484d;
const TAG = 'HarmoniosSimulator';

export default class HarmoniosSimulatorAbility extends UIAbility {
  private localState: LocalStorage = new LocalStorage();
  private mainWindow: window.Window | undefined = undefined;
  private incomingWantSeq: number = 0;
  private readonly avoidAreaListener = (): void => { this.updateSafeArea(); };

  private pxToVp(px: number): number {
    try {
      const d = display.getDefaultDisplaySync();
      return (px * 160) / d.densityDPI;
    } catch (_) {
      return px / 3;
    }
  }

  private updateSafeArea(): void {
    const mainWindow = this.mainWindow;
    if (!mainWindow) return;
    try {
      const system = mainWindow.getWindowAvoidArea(window.AvoidAreaType.TYPE_SYSTEM);
      const cutout = mainWindow.getWindowAvoidArea(window.AvoidAreaType.TYPE_CUTOUT);
      const navigation = mainWindow.getWindowAvoidArea(window.AvoidAreaType.TYPE_NAVIGATION_INDICATOR);
      const keyboard = mainWindow.getWindowAvoidArea(window.AvoidAreaType.TYPE_KEYBOARD);
      const topPx = Math.max(system.topRect.height, cutout.topRect.height);
      const leftPx = Math.max(system.leftRect.width, cutout.leftRect.width, navigation.leftRect.width);
      const bottomPx = Math.max(system.bottomRect.height, cutout.bottomRect.height, navigation.bottomRect.height,
        keyboard.bottomRect.height);
      const rightPx = Math.max(system.rightRect.width, cutout.rightRect.width, navigation.rightRect.width);
      this.localState.setOrCreate('safeTop', this.pxToVp(topPx));
      this.localState.setOrCreate('safeLeft', this.pxToVp(leftPx));
      this.localState.setOrCreate('safeBottom', this.pxToVp(bottomPx));
      this.localState.setOrCreate('safeRight', this.pxToVp(rightPx));
    } catch (error) {
      hilog.error(DOMAIN, TAG, 'Safe area update failed: %{public}s', String(error));
    }
  }

  private async updateSystemBars(colorMode?: number): Promise<void> {
    try {
      const mode = colorMode ?? this.context.resourceManager.getConfigurationSync().colorMode;
      const dark = mode === ConfigurationConstant.ColorMode.COLOR_MODE_DARK;
      if (dark || mode === ConfigurationConstant.ColorMode.COLOR_MODE_LIGHT) {
        this.localState.setOrCreate('guestInterfaceStyle', dark ? 2 : 1);
      }
      const mainWindow = this.mainWindow;
      if (!mainWindow) return;
      await mainWindow.setWindowSystemBarProperties({
        statusBarColor: '#00000000',
        statusBarContentColor: '#FFFFFF'
      });
    } catch (error) {
      hilog.error(DOMAIN, TAG, 'System bar update failed: %{public}s', String(error));
    }
  }

  onConfigurationUpdate(newConfig: Configuration): void {
    this.updateSystemBars(newConfig.colorMode);
    this.updateSafeArea();
  }

  private persistHostLocaleDefaults(): void {
    try {
      const appFilesDir = this.context.getApplicationContext().filesDir;
      const cacheDir = `${appFilesDir}/ios-root/System/Library/Caches/harmonios`;
      if (!fs.accessSync(cacheDir)) {
        fs.mkdirSync(cacheDir, true);
      }
      const locale = i18n.System.getSystemLocale();
      const region = i18n.System.getSystemRegion();
      const rawLanguages = i18n.System.getSystemLanguages();
      const languages = Array.isArray(rawLanguages) ? rawLanguages.slice(0, 2) : [];
      const payload = JSON.stringify({
        locale: locale ?? '',
        region: region ?? '',
        languages: languages
      });
      const file = fs.openSync(
        `${cacheDir}/host_locale.json`,
        fs.OpenMode.CREATE | fs.OpenMode.TRUNC | fs.OpenMode.WRITE_ONLY
      );
      try {
        fs.writeSync(file.fd, payload);
      } finally {
        fs.closeSync(file);
      }
      hilog.info(DOMAIN, TAG, 'Synced host locale defaults: %{public}s', payload);
    } catch (error) {
      hilog.warn(DOMAIN, TAG, 'Failed to persist host locale defaults: %{public}s', String(error));
    }
  }

  private syncActiveVmFromWant(want: Want): void {
    const params = want.parameters;
    if (!params) {
      return;
    }
    const hasVmParam =
      params['vmOsType'] !== undefined ||
      params['vmRootDir'] !== undefined ||
      params['vmCacheModule'] !== undefined ||
      params['vmSystmModule'] !== undefined ||
      params['vmDeviceModel'] !== undefined;
    if (!hasVmParam) {
      return;
    }
    const osType = params['vmOsType'] !== undefined ? String(params['vmOsType']) : 'ios';
    const rootDir = params['vmRootDir'] !== undefined ? String(params['vmRootDir']) : '';
    const cacheModule = params['vmCacheModule'] !== undefined ? String(params['vmCacheModule']) : '';
    const systmModule = params['vmSystmModule'] !== undefined ? String(params['vmSystmModule']) : '';
    const deviceModel = params['vmDeviceModel'] !== undefined ? String(params['vmDeviceModel']).trim() : '';
    try {
      const appFilesDir = this.context.getApplicationContext().filesDir;
      if (!fs.accessSync(appFilesDir)) {
        fs.mkdirSync(appFilesDir, true);
      }
      const record: Record<string, Object> = {
        'osType': osType,
        'rootDir': rootDir,
        'cacheModule': cacheModule,
        'systmModule': systmModule
      };
      if (deviceModel.length > 0) {
        record['deviceModel'] = deviceModel;
      }
      const payload = JSON.stringify(record);
      const file = fs.openSync(
        `${appFilesDir}/active_vm.json`,
        fs.OpenMode.CREATE | fs.OpenMode.TRUNC | fs.OpenMode.WRITE_ONLY
      );
      try {
        fs.writeSync(file.fd, payload);
      } finally {
        fs.closeSync(file);
      }
      hilog.info(DOMAIN, TAG, 'Synced active VM from want: %{public}s', payload);
    } catch (error) {
      hilog.warn(DOMAIN, TAG, 'Failed to persist active VM: %{public}s', String(error));
    }
  }

  onCreate(want: Want, _launchParam: AbilityConstant.LaunchParam): void {
    hilog.info(DOMAIN, TAG, 'HarmoniosSimulatorAbility onCreate: %{public}s', JSON.stringify(want.parameters));
    this.persistHostLocaleDefaults();
    this.syncActiveVmFromWant(want);
    this.localState.setOrCreate('simulatorWant', want);
    this.localState.setOrCreate('simulatorWantSeq', ++this.incomingWantSeq);
    this.localState.setOrCreate('simulatorActive', true);
    this.updateSystemBars();
  }

  onNewWant(want: Want, _launchParam: AbilityConstant.LaunchParam): void {
    hilog.info(DOMAIN, TAG, 'HarmoniosSimulatorAbility onNewWant: %{public}s', JSON.stringify(want.parameters));
    this.syncActiveVmFromWant(want);
    this.localState.setOrCreate('simulatorWant', want);
    this.localState.setOrCreate('simulatorWantSeq', ++this.incomingWantSeq);
  }

  private applyEdgeAntiMistouch(): void {
    const mainWindow = this.mainWindow;
    if (!mainWindow) return;
    // Prevent accidental edge back gestures and require double-swipe to reveal
    // HarmonyOS status bar / bottom navigation pill (game-grade edge guard).
    try {
      mainWindow.setGestureBackEnabled(false).catch((err: Error) => {
        hilog.warn(DOMAIN, TAG, 'setGestureBackEnabled(false) unsupported/failed: %{public}s', String(err));
      });
    } catch (_) {}
    try {
      mainWindow.setSpecificSystemBarEnabled('status', false, true).catch(() => {});
      mainWindow.setSpecificSystemBarEnabled('navigationIndicator', false, true).catch(() => {});
      mainWindow.setSpecificSystemBarEnabled('navigation', false, true).catch(() => {});
    } catch (_) {}
  }

  onWindowStageCreate(windowStage: window.WindowStage): void {
    hilog.info(DOMAIN, TAG, 'HarmoniosSimulatorAbility onWindowStageCreate');
    try {
      const mainWindow = windowStage.getMainWindowSync();
      this.mainWindow = mainWindow;
      simulatorHardwareBridge.attachWindow(mainWindow);
      mainWindow.on('avoidAreaChange', this.avoidAreaListener);
      mainWindow.setWindowKeepScreenOn(true).catch(() => {});
      mainWindow.setWindowSystemBarEnable([]).catch(() => {});
      mainWindow.setPreferredOrientation(window.Orientation.PORTRAIT).catch((err: Error) => {
        hilog.warn(DOMAIN, TAG, 'setPreferredOrientation failed: %{public}s', String(err));
      });
      this.applyEdgeAntiMistouch();
      mainWindow.setWindowLayoutFullScreen(true).then(() => {
        this.applyEdgeAntiMistouch();
        this.updateSafeArea();
        this.updateSystemBars();
      }).catch((error: Error) => {
        hilog.error(DOMAIN, TAG, 'Immersive layout failed: %{public}s', String(error));
      });
      this.updateSafeArea();
    } catch (_) {}
    windowStage.loadContent('pages/SimulatorRunner', this.localState, (err) => {
      if (err.code) {
        hilog.error(DOMAIN, TAG, 'Failed to load SimulatorRunner: %{public}s', JSON.stringify(err));
        return;
      }
      this.applyEdgeAntiMistouch();
      this.updateSafeArea();
      this.updateSystemBars();
    });
  }

  onWindowStageDestroy(): void {
    if (this.mainWindow) {
      simulatorHardwareBridge.detachWindow(this.mainWindow);
    }
    this.mainWindow?.off('avoidAreaChange', this.avoidAreaListener);
    this.mainWindow = undefined;
  }

  onForeground(): void {
    this.localState.setOrCreate('simulatorActive', true);
    this.applyEdgeAntiMistouch();
  }

  onBackground(): void {
    this.localState.setOrCreate('simulatorActive', false);
  }
}
