export const probeRuntimeLoad: () => string;

export interface ProbeResult {
  mode: string;
  status: string;
  detail: string;
  value: number;
  errno: number;
  signal: number;
  traps: number;
  faultPc: string;
  faultAddress: string;
  syscall: string;
  selfRebaseWitness: boolean;
  dyldEntered: boolean;
  appExecuted: boolean;
  requestPath: string;
  message: string;
  unsupportedCalls: string;
}

export interface RuntimeVerificationResult {
  runtimeExecutionAttempted: boolean;
  dyldEntered: boolean;
  runtimeExecutionVerified: boolean;
  appExecuted: boolean;
  sceneInjectionEntered: boolean;
  sceneCreated: boolean;
  windowCreated: boolean;
  validFrameGenerated: boolean;
  secondFrameVerified: boolean;
  contentUpdateVerified: boolean;
  redToBlueVerified: boolean;
  diagnosticTimedOut: boolean;
  validFrameCount: number;
  firstValidFrameSequence: number;
  secondValidFrameSequence: number;
  latestValidFrameSequence: number;
  firstValidFrameHash: string;
  secondValidFrameHash: string;
  latestValidFrameHash: string;
  lifecycleStage: string;
  targetImageStatus: string;
  runtimeStatus: string;
  traps: number;
  signal: number;
  faultPc: string;
  faultAddress: string;
}

export interface DiagnosticsResult {
  runtime: string;
  rawProbe: ProbeResult;
  machoProbe: ProbeResult;
  packagedProbe: ProbeResult;
  targetImage: ProbeResult;
  darwinProbe: ProbeResult;
  pacProbe: ProbeResult;
  bootStackProbe: ProbeResult;
  rebaseProbe: ProbeResult;
  dyldBootstrap: ProbeResult;
  runtimeVerification: RuntimeVerificationResult;
  compatReport: string;
  caRendererProbe: string;
  frameDiagnostics: string;
}

export interface RenderSurfaceResult {
  success: boolean;
  attached: boolean;
  status: string;
}

export interface NetworkProbeResult {
  success: boolean;
  stage: string;
  errno: number;
  sent: number;
  received: number;
  detail: string;
}

export interface GuestSurfaceOptions {
  dataRoot?: string;
  hostedInSimulator?: boolean;
  id: string; width: number; height: number; pixelRatio: number;
  top: number; left: number; bottom: number; right: number; visible: boolean;
  interfaceStyle?: number;
}
export interface GuestTargetDescriptor { readonly __nativeGuestTarget: boolean; }
export interface LoadedGuestRuntime { runtime: RuntimeExports; descriptor: GuestTargetDescriptor; }
export const loadRuntimeSession: (cacheLibraryName: string, systmModuleName?: string) => LoadedGuestRuntime;

export interface IosSimulatorStartResult {
  success: boolean;
  error: string;
}

export interface RuntimeExports {
  startIosSimulator?: (iosRoot: string, hostFilesDir: string, width?: number, height?: number, ppi?: number, refreshHz?: number) => IosSimulatorStartResult;
  stopIosSimulator?: () => boolean;
  dispatchIosSimulatorTouch?: (finger: number, phase: number, normX: number, normY: number, timeNs?: number) => boolean;
  dispatchIosSimulatorButton?: (usagePage: number, usage: number, down: boolean, timeNs?: number) => boolean;
  dispatchIosSimulatorScroll?: (dx: number, dy: number, timeNs?: number) => boolean;
  dispatchIosSimulatorHinge?: (angleDeg: number, posture: number) => void;
  setIosSimulatorDuoShowBezel?: (show: boolean) => void;
  setIosSimulatorCreaseRegion?: (x: number, y: number, w: number, h: number) => void;
  setIosSimulatorDisplayGeometry?: (widthPx: number, heightPx: number, ppi: number, hz: number) => void;
  setIosSimulatorDeviceModel?: (model: string) => void;
  dispatchIosSimulatorOrientation?: (orientation: number, timeNs?: number) => boolean;
  dispatchIosSimulatorMotion?: (ax: number, ay: number, az: number, gx: number, gy: number, gz: number, timeNs?: number) => boolean;
  getIosSimulatorStatus?: () => string;
  getIosSimulatorPerfSnapshot?: () => string;
  attachIosSimulatorAppWindow?: (pid: number, sessionHandle: number, bundleId?: string) => boolean;
  detachIosSimulatorAppWindow?: (pid: number) => boolean;
  createProjectedWindow?: (id: string, width: number, height: number, pixelRatio: number) => number;
  destroyProjectedWindow?: (handle: number) => boolean;
  setActiveProjectedWindow?: (handle: number) => boolean;
  openIosSimulatorApp?: (bundleId: string) => boolean;
  setIosSimulatorBattery?: (percent: number, charging: boolean, external: boolean) => boolean;
  setIosSimulatorCellular?: (inService: boolean, bars: number, dataNetworkType: number, carrierName: string) => boolean;
  setIosSimulatorLocation?: (
    lat: number, lon: number, alt: number, accuracy: number, speed: number, course: number,
    timestampMs: number, city: string, state: string, country: string, countryCode: string,
    subLocality: string, street: string, postalCode: string
  ) => boolean;
  scanIosRootApps?: (iosRoot: string, iconCacheDir?: string) => string;
  startIosAppBridgeServer?: (iosRoot: string, iconCacheDir?: string) => boolean;
  startGuestSession: (target: GuestTargetDescriptor, executable: string, sysroot: string, surface?: GuestSurfaceOptions) => Promise<number>;
  startGuestSessionByTargetSo?: (targetSoName: string, executable: string, sysroot: string, surface?: GuestSurfaceOptions) => Promise<number>;
  attachGuestSessionSurface: (handle: number, id: string, width: number, height: number, pixelRatio: number) => RenderSurfaceResult;
  detachGuestSessionSurface: (handle: number, preserveSession?: boolean) => RenderSurfaceResult;
  setGuestSessionVisible: (handle: number, visible: boolean) => RenderSurfaceResult;
  setGuestSessionInterfaceStyle: (handle: number, style: number) => boolean;
  setGuestInterfaceStyle: (style: number) => boolean;
  setGuestSessionSafeArea: (handle: number, top: number, left: number, bottom: number, right: number) => RenderSurfaceResult;
  stopGuestSession: (handle: number) => Promise<boolean>;
  getGuestSessionState: (handle: number, sampleRoot?: boolean) => string;
  getGuestSessionFrames: (handle: number) => string;
  dispatchGuestSessionTouch: (handle: number, type: number, x: number, y: number, pointerId?: number) => boolean;
  getGuestSessionTextFocus: (handle: number) => boolean;
  dispatchGuestSessionText: (handle: number, operation: number, text: string, count: number) => boolean;
  pollGuestSessionWebViews: (handle: number) => string;
  postGuestSessionWebViewEvent: (handle: number, type: string, webViewId: number, evalId: number, arg1: string, arg2: string, arg3: string, flags: number) => boolean;
  pollGuestSessionDocumentPicker: (handle: number) => string;
  postGuestSessionDocumentPickerResult: (handle: number, requestId: number, cancelled: boolean, pathsJson: string) => boolean;
  pollGuestSessionShare: (handle: number) => string;
  pollGuestSessionOutboundRoute?: (handle: number) => string;
  postGuestSessionShareResult: (handle: number, requestId: number, completed: boolean) => boolean;
  postGuestSessionOpenUrl: (handle: number, url: string) => boolean;
  pollGuestSessionHttpRequests?: (handle: number) => string;
  postGuestSessionHttpResponse?: (handle: number, requestId: number, statusCode: number, headersJson: string, body: ArrayBuffer, errorCode: number, errorMsg: string) => boolean;
  attachGuestGlesSurface?: (handle: number, surfaceId: string, width: number, height: number) => boolean;
  detachGuestGlesSurface?: (handle: number) => void;
  runDiagnostics: (directory: string, executable: string, sysroot: string) => Promise<DiagnosticsResult>;
  getPrivateDiagnosticState: () => string;
  runPrivateDiagnostics: (directory: string, executable: string, sysroot: string) => Promise<DiagnosticsResult>;
  attachRenderSurface: (id: string, width: number, height: number, pixelRatio?: number) => RenderSurfaceResult;
  detachRenderSurface: () => RenderSurfaceResult;
  setGuestSafeArea: (top: number, left: number, bottom: number, right: number) => void;
  dispatchTouchEvent: (type: number, x: number, y: number, pointerId?: number) => boolean;
  cancelDiagnostics: () => void;
  vulkanPreflight: () => string;
  metalRenderProbe: () => string;
  caRendererProbe: () => string;
  getFrameDiagnostics: () => string;
  setLiquidGlassEnabled: (enabled: boolean) => boolean;
  resetFrameDiagnostics: () => string;
}
export const loadRuntime: (cacheLibraryName: string, systmModuleName?: string) => RuntimeExports;
