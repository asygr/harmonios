import { display, UIContext } from '@kit.ArkUI';
import { hilog } from '@kit.PerformanceAnalysisKit';

const DOMAIN = 0x484d;
const TAG = 'HarmoniosDuoBridge';

export const DUO_MODEL: string = 'iPhone19,4';

export interface DuoDisplayConfig {
  width: number;
  height: number;
  ppi: number;
  hz: number;
}

// Outer cover display: 466x678 pt @3x (from Xcode iPhone Duo.simdevicetype capabilities.plist)
export const DUO_OUTER_DISPLAY: DuoDisplayConfig = {
  width: 1398,
  height: 2034,
  ppi: 460,
  hz: 120,
};

// Inner unfolded display: 951x669 pt @3x landscape (native 2007x2853, nativeOrientation=270)
export const DUO_INNER_DISPLAY: DuoDisplayConfig = {
  width: 2853,
  height: 2007,
  ppi: 460,
  hz: 120,
};

export const DUO_POSTURE_FOLDED: number = 0;
export const DUO_POSTURE_HALF_FOLDED: number = 1;
export const DUO_POSTURE_EXPANDED: number = 2;

export type DuoHostClass = 'native-wide-fold' | 'native-flip-wide' | 'adaptive-case';

export interface DuoCreaseRectPt {
  x: number;
  y: number;
  width: number;
  height: number;
}

export interface DuoViewportRect {
  width: number;
  height: number;
  scale: number;
}

export interface DuoHostCallbacks {
  onFoldAngleChange?: (angleDeg: number, posture: number) => void;
  onFoldStatusChange?: (posture: number) => void;
  onDisplayModeChange?: (mode: number) => void;
}

// Fixed basis rotations matching external_refs/iDroid/app/src/dev/idroid/panel/MotionAxes.java
export enum SensorRotation {
  ROTATION_0 = 0,
  ROTATION_90 = 1,
  ROTATION_180 = 2,
  ROTATION_270 = 3,
}

export interface SensorVec2 {
  x: number;
  y: number;
}

const ANGLE_THROTTLE_MS: number = 16;
const ANGLE_MIN_DELTA_DEG: number = 0.5;
const STATUS_DEBOUNCE_MS: number = 150;

export function isFoldableDevice(): boolean {
  try {
    return display.isFoldable();
  } catch (_) {
    return false;
  }
}

export function classifyHostDisplay(widthPx: number, heightPx: number): DuoHostClass {
  if (!isFoldableDevice() || widthPx <= 0 || heightPx <= 0) {
    return 'adaptive-case';
  }
  const longSide = Math.max(widthPx, heightPx);
  const shortSide = Math.min(widthPx, heightPx);
  const aspect = longSide / shortSide;
  if (aspect >= 1.30 && aspect <= 1.55) {
    return 'native-wide-fold';
  }
  if ((aspect > 1.55 && aspect <= 1.70) || (aspect >= 0.95 && aspect <= 1.10)) {
    return 'native-flip-wide';
  }
  return 'adaptive-case';
}

export function postureFromAngle(angleDeg: number): number {
  const clamped = Math.max(0, Math.min(180, angleDeg));
  if (clamped < 30) {
    return DUO_POSTURE_FOLDED;
  }
  if (clamped > 150) {
    return DUO_POSTURE_EXPANDED;
  }
  return DUO_POSTURE_HALF_FOLDED;
}

export function defaultAngleForPosture(posture: number): number {
  if (posture === DUO_POSTURE_FOLDED) {
    return 0;
  }
  if (posture === DUO_POSTURE_HALF_FOLDED) {
    return 90;
  }
  return 180;
}

export function resolveDuoDisplayForPosture(posture: number): DuoDisplayConfig {
  return posture === DUO_POSTURE_FOLDED ? DUO_OUTER_DISPLAY : DUO_INNER_DISPLAY;
}

export function mapFoldStatusToPosture(status: display.FoldStatus): number {
  if (status === display.FoldStatus.FOLD_STATUS_FOLDED) {
    return DUO_POSTURE_FOLDED;
  }
  if (status === display.FoldStatus.FOLD_STATUS_HALF_FOLDED) {
    return DUO_POSTURE_HALF_FOLDED;
  }
  if (status === display.FoldStatus.FOLD_STATUS_EXPANDED) {
    return DUO_POSTURE_EXPANDED;
  }
  return DUO_POSTURE_EXPANDED;
}

export function queryCurrentPosture(): number {
  if (!isFoldableDevice()) {
    return DUO_POSTURE_FOLDED;
  }
  try {
    return mapFoldStatusToPosture(display.getFoldStatus());
  } catch (_) {
    return DUO_POSTURE_FOLDED;
  }
}

export function queryCreaseRectsGuestPt(
  viewportW: number,
  viewportH: number,
  guestW: number,
  guestH: number,
  _uiContext?: UIContext
): DuoCreaseRectPt[] {
  if (!isFoldableDevice() || viewportW <= 0 || viewportH <= 0 || guestW <= 0 || guestH <= 0) {
    return [];
  }
  try {
    const region = display.getCurrentFoldCreaseRegion();
    const rects = region?.creaseRects;
    if (!rects || rects.length === 0) {
      return [];
    }
    const sx = guestW / viewportW;
    const sy = guestH / viewportH;
    const out: DuoCreaseRectPt[] = [];
    for (const r of rects) {
      const w = Math.max(0, r.width * sx);
      const h = Math.max(0, r.height * sy);
      if (w <= 0 || h <= 0) {
        continue;
      }
      out.push({
        x: Math.max(0, Math.min(guestW, r.left * sx)),
        y: Math.max(0, Math.min(guestH, r.top * sy)),
        width: w,
        height: h,
      });
    }
    return out;
  } catch (_) {
    return [];
  }
}

export function computeDuoViewport(
  availW: number,
  availH: number,
  targetW: number,
  targetH: number
): DuoViewportRect {
  const safeAvailW = Math.max(1, availW);
  const safeAvailH = Math.max(1, availH);
  if (targetW <= 0 || targetH <= 0) {
    return { width: safeAvailW, height: safeAvailH, scale: 1 };
  }
  const scale = Math.min(safeAvailW / targetW, safeAvailH / targetH);
  if (!Number.isFinite(scale) || scale <= 0) {
    return { width: safeAvailW, height: safeAvailH, scale: 1 };
  }
  return {
    width: Math.max(1, targetW * scale),
    height: Math.max(1, targetH * scale),
    scale: scale,
  };
}

export function portraitRotationForSize(physicalWidth: number, physicalHeight: number): SensorRotation {
  return physicalWidth > physicalHeight ? SensorRotation.ROTATION_270 : SensorRotation.ROTATION_0;
}

export function remapSensorRotation(rotation: SensorRotation, x: number, y: number): SensorVec2 {
  if (rotation === SensorRotation.ROTATION_90) {
    return { x: -y, y: x };
  }
  if (rotation === SensorRotation.ROTATION_180) {
    return { x: -x, y: -y };
  }
  if (rotation === SensorRotation.ROTATION_270) {
    return { x: y, y: -x };
  }
  return { x: x, y: y };
}

export class DuoHostBridge {
  private started: boolean = false;
  private callbacks: DuoHostCallbacks = {};
  private lastAngleEmitMs: number = 0;
  private lastAngleDeg: number = -1;
  private statusDebounceTimer: number = -1;
  private modeDebounceTimer: number = -1;
  private pendingStatusPosture: number = DUO_POSTURE_EXPANDED;
  private pendingDisplayMode: number = 0;

  private readonly angleListener: (angles: Array<number>) => void = (angles: Array<number>) => {
    if (!angles || angles.length === 0) {
      return;
    }
    const raw = angles[0];
    if (!Number.isFinite(raw)) {
      return;
    }
    const clamped = Math.max(0, Math.min(180, raw));
    const now = Date.now();
    const delta = this.lastAngleDeg < 0 ? 180 : Math.abs(clamped - this.lastAngleDeg);
    if (now - this.lastAngleEmitMs < ANGLE_THROTTLE_MS && delta < ANGLE_MIN_DELTA_DEG) {
      return;
    }
    this.lastAngleEmitMs = now;
    this.lastAngleDeg = clamped;
    this.callbacks.onFoldAngleChange?.(clamped, postureFromAngle(clamped));
  };

  private readonly statusListener: (status: display.FoldStatus) => void = (status: display.FoldStatus) => {
    this.pendingStatusPosture = mapFoldStatusToPosture(status);
    if (this.statusDebounceTimer !== -1) {
      clearTimeout(this.statusDebounceTimer);
    }
    this.statusDebounceTimer = setTimeout(() => {
      this.statusDebounceTimer = -1;
      this.callbacks.onFoldStatusChange?.(this.pendingStatusPosture);
    }, STATUS_DEBOUNCE_MS);
  };

  private readonly modeListener: (mode: display.FoldDisplayMode) => void = (mode: display.FoldDisplayMode) => {
    this.pendingDisplayMode = Number(mode);
    if (this.modeDebounceTimer !== -1) {
      clearTimeout(this.modeDebounceTimer);
    }
    this.modeDebounceTimer = setTimeout(() => {
      this.modeDebounceTimer = -1;
      this.callbacks.onDisplayModeChange?.(this.pendingDisplayMode);
    }, STATUS_DEBOUNCE_MS);
  };

  start(callbacks: DuoHostCallbacks): void {
    this.callbacks = callbacks;
    if (this.started || !isFoldableDevice()) {
      return;
    }
    this.started = true;
    try {
      display.on('foldAngleChange', this.angleListener);
    } catch (err) {
      hilog.warn(DOMAIN, TAG, 'foldAngleChange subscribe unavailable: %{public}s', String(err));
    }
    try {
      display.on('foldStatusChange', this.statusListener);
    } catch (err) {
      hilog.warn(DOMAIN, TAG, 'foldStatusChange subscribe unavailable: %{public}s', String(err));
    }
    try {
      display.on('foldDisplayModeChange', this.modeListener);
    } catch (err) {
      hilog.warn(DOMAIN, TAG, 'foldDisplayModeChange subscribe unavailable: %{public}s', String(err));
    }
  }

  stop(): void {
    if (this.statusDebounceTimer !== -1) {
      clearTimeout(this.statusDebounceTimer);
      this.statusDebounceTimer = -1;
    }
    if (this.modeDebounceTimer !== -1) {
      clearTimeout(this.modeDebounceTimer);
      this.modeDebounceTimer = -1;
    }
    if (!this.started) {
      return;
    }
    this.started = false;
    try {
      display.off('foldAngleChange', this.angleListener);
    } catch (_) {}
    try {
      display.off('foldStatusChange', this.statusListener);
    } catch (_) {}
    try {
      display.off('foldDisplayModeChange', this.modeListener);
    } catch (_) {}
    this.lastAngleEmitMs = 0;
    this.lastAngleDeg = -1;
  }
}
