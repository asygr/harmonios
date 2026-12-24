import { abilityAccessCtrl, common, Permissions } from '@kit.AbilityKit';
import { window } from '@kit.ArkUI';
import { access, ble, connection, wifiManager } from '@kit.ConnectivityKit';
import { geoLocationManager } from '@kit.LocationKit';
import { hilog } from '@kit.PerformanceAnalysisKit';
import { sensor } from '@kit.SensorServiceKit';

const DOMAIN = 0x484d;
const TAG = 'HarmoniosHwBridge';

// Apple CoreBluetooth CBManagerState values
export const CB_STATE_UNKNOWN = 0;
export const CB_STATE_RESETTING = 1;
export const CB_STATE_UNSUPPORTED = 2;
export const CB_STATE_UNAUTHORIZED = 3;
export const CB_STATE_POWERED_OFF = 4;
export const CB_STATE_POWERED_ON = 5;

export interface HardwarePermissionState {
  microphoneGranted: boolean;
  bluetoothGranted: boolean;
  locationGranted: boolean;
  cameraGranted: boolean;
  bluetoothCbState: number;
  bluetoothPoweredOn: boolean;
}

export interface HostLocationFix {
  latitude: number;
  longitude: number;
  altitude: number;
  accuracy: number;
  speed: number;
  direction: number;
  timestampMs: number;
  city: string;
  state: string;
  country: string;
  countryCode: string;
  subLocality: string;
  street: string;
  postalCode: string;
}

export interface HostWifiReport {
  powered: boolean;
  associated: boolean;
  rssi: number;
  frequency: number;
  linkSpeed: number;
  security: number;
  ssid: string;
  bssid: string;
}

type BluetoothStateListener = (cbState: number, poweredOn: boolean) => void;
type BtLeAdvListener = (deviceId: string, addrType: number, connectable: boolean, rssi: number, data: ArrayBuffer) => void;
type BtClassicDeviceListener = (deviceId: string, cod: number, rssi: number, name: string) => void;
type WifiReportListener = (report: HostWifiReport) => void;
type WifiScanLinesListener = (lines: string) => void;
type LocationFixListener = (fix: HostLocationFix) => void;
type OrientationListener = (orientation: number) => void;
type MotionListener = (ax: number, ay: number, az: number, gx: number, gy: number, gz: number) => void;

class SimulatorHardwareBridgeImpl {
  private activeWindow: window.Window | undefined = undefined;
  private lastAppliedBrightness: number = -1;
  private lastAppliedBrightnessSeq: number = 0;
  private micGranted: boolean = false;
  private btGranted: boolean = false;
  private locGranted: boolean = false;
  private camGranted: boolean = false;
  private btCbState: number = CB_STATE_POWERED_ON;
  private btPoweredOn: boolean = true;
  private btListener: BluetoothStateListener | undefined = undefined;
  private btSubscribed: boolean = false;
  private btLeAdvListener: BtLeAdvListener | undefined = undefined;
  private btClassicListener: BtClassicDeviceListener | undefined = undefined;
  private btLeScanning: boolean = false;
  private btClassicScanning: boolean = false;
  private wifiReportListener: WifiReportListener | undefined = undefined;
  private wifiScanListener: WifiScanLinesListener | undefined = undefined;
  private wifiSubscribed: boolean = false;
  private lastWifiScanMs: number = 0;
  private locListener: LocationFixListener | undefined = undefined;
  private locSubscribed: boolean = false;
  private lastGeocodedLat: number = 0;
  private lastGeocodedLon: number = 0;
  private hasGeocoded: boolean = false;
  private lastFix: HostLocationFix | undefined = undefined;
  private accelSubscribed: boolean = false;
  private gyroSubscribed: boolean = false;
  private orientListener: OrientationListener | undefined = undefined;
  private motionListener: MotionListener | undefined = undefined;
  private lastOrientation: number = 0;
  private filteredAx: number = 0;
  private filteredAy: number = 0;
  private filteredAz: number = 0;
  private hasFilteredAccel: boolean = false;
  private pendingOrientation: number = 0;
  private pendingOrientationSinceMs: number = 0;
  private lastAx: number = 0;
  private lastAy: number = -1;
  private lastAz: number = 0;
  private lastGx: number = 0;
  private lastGy: number = 0;
  private lastGz: number = 0;
  private lastMotionEmitMs: number = 0;

  private readonly onAccelData = (data: sensor.AccelerometerResponse): void => {
    const g = 9.80665;
    const rawAx = data.x / g;
    const rawAy = data.y / g;
    const rawAz = data.z / g;
    if (!this.hasFilteredAccel) {
      this.filteredAx = rawAx;
      this.filteredAy = rawAy;
      this.filteredAz = rawAz;
      this.hasFilteredAccel = true;
    } else {
      const alpha = 0.2;
      this.filteredAx += alpha * (rawAx - this.filteredAx);
      this.filteredAy += alpha * (rawAy - this.filteredAy);
      this.filteredAz += alpha * (rawAz - this.filteredAz);
    }
    this.lastAx = rawAx;
    this.lastAy = rawAy;
    this.lastAz = rawAz;
    const ax = this.filteredAx;
    const ay = this.filteredAy;
    const az = this.filteredAz;
    const derived = this.deriveDeviceOrientation(ax, ay, az);
    if (derived !== 0 && derived !== this.lastOrientation) {
      const now = Date.now();
      if (derived !== this.pendingOrientation) {
        this.pendingOrientation = derived;
        this.pendingOrientationSinceMs = now;
      } else if (now - this.pendingOrientationSinceMs >= 180) {
        this.lastOrientation = derived;
        this.pendingOrientation = 0;
        hilog.info(DOMAIN, TAG, 'Orientation changed -> %{public}d (ax=%{public}s ay=%{public}s az=%{public}s)', derived, ax.toFixed(2), ay.toFixed(2), az.toFixed(2));
        this.orientListener?.(derived);
      }
    } else {
      this.pendingOrientation = 0;
    }
    this.emitMotionIfDue();
  };

  private readonly onGyroData = (data: sensor.GyroscopeResponse): void => {
    this.lastGx = data.x;
    this.lastGy = data.y;
    this.lastGz = data.z;
    this.emitMotionIfDue();
  };

  private deriveDeviceOrientation(ax: number, ay: number, az: number): number {
    const absX = Math.abs(ax);
    const absY = Math.abs(ay);
    const absZ = Math.abs(az);
    if (absZ > 0.90 && absX < 0.25 && absY < 0.25) {
      return az > 0 ? 5 : 6; // face up / face down
    }
    if (absY >= absX * 1.15 && absY > 0.45) {
      return ay > 0 ? 1 : 2; // portrait / portrait upside down
    }
    if (absX >= absY * 1.15 && absX > 0.45) {
      return ax > 0 ? 3 : 4; // landscape right / landscape left
    }
    return 0;
  }

  private emitMotionIfDue(): void {
    const now = Date.now();
    if (now - this.lastMotionEmitMs < 50) {
      return;
    }
    this.lastMotionEmitMs = now;
    this.motionListener?.(this.lastAx, this.lastAy, this.lastAz, this.lastGx, this.lastGy, this.lastGz);
  }

  startMotionSensors(onOrientation: OrientationListener, onMotion: MotionListener): void {
    this.orientListener = onOrientation;
    this.motionListener = onMotion;
    if (!this.accelSubscribed) {
      try {
        sensor.on(sensor.SensorId.ACCELEROMETER, this.onAccelData, { interval: 50000000 });
        this.accelSubscribed = true;
      } catch (err) {
        hilog.warn(DOMAIN, TAG, 'ACCELEROMETER unavailable: %{public}s', String(err));
      }
    }
    if (!this.gyroSubscribed) {
      try {
        sensor.on(sensor.SensorId.GYROSCOPE, this.onGyroData, { interval: 50000000 });
        this.gyroSubscribed = true;
      } catch (err) {
        hilog.warn(DOMAIN, TAG, 'GYROSCOPE unavailable: %{public}s', String(err));
      }
    }
  }

  stopMotionSensors(): void {
    this.orientListener = undefined;
    this.motionListener = undefined;
    if (this.accelSubscribed) {
      try {
        sensor.off(sensor.SensorId.ACCELEROMETER, this.onAccelData);
      } catch (_) {}
      this.accelSubscribed = false;
    }
    if (this.gyroSubscribed) {
      try {
        sensor.off(sensor.SensorId.GYROSCOPE, this.onGyroData);
      } catch (_) {}
      this.gyroSubscribed = false;
    }
  }

  private readonly onHostBtStateChange = (state: access.BluetoothState): void => {
    this.updateBluetoothFromHostState(state);
  };

  private readonly onHostBleDeviceFind = (results: Array<ble.ScanResult>): void => {
    if (!this.btLeAdvListener || !results) {
      return;
    }
    for (let i = 0; i < results.length; i++) {
      const r = results[i];
      if (!r || !r.deviceId) {
        continue;
      }
      const rssi = Number.isFinite(r.rssi) ? Math.round(r.rssi) : -60;
      const connectable = r.connectable !== false;
      const data = r.data ?? new ArrayBuffer(0);
      this.btLeAdvListener(r.deviceId, 0, connectable, rssi, data);
    }
  };

  private readonly onHostClassicDiscovery = (results: Array<connection.DiscoveryResult>): void => {
    if (!this.btClassicListener || !results) {
      return;
    }
    for (let i = 0; i < results.length; i++) {
      const r = results[i];
      if (!r || !r.deviceId || !r.deviceName) {
        continue;
      }
      const rssi = Number.isFinite(r.rssi) ? Math.round(r.rssi) : -60;
      const cod = r.deviceClass?.classOfDevice ?? 0;
      this.btClassicListener(r.deviceId, cod, rssi, r.deviceName);
    }
  };

  private readonly onHostClassicDeviceFindFallback = (deviceIds: Array<string>): void => {
    if (!this.btClassicListener || !deviceIds) {
      return;
    }
    for (let i = 0; i < deviceIds.length; i++) {
      const id = deviceIds[i];
      if (!id) {
        continue;
      }
      try {
        const name = connection.getRemoteDeviceName(id);
        if (!name) {
          continue;
        }
        let cod = 0;
        try {
          cod = connection.getRemoteDeviceClass(id)?.classOfDevice ?? 0;
        } catch (_) {}
        this.btClassicListener(id, cod, -60, name);
      } catch (_) {}
    }
  };

  private readonly onHostWifiStateChange = (_state: number): void => {
    this.refreshHostWifiState();
    this.refreshHostWifiScans();
  };

  private readonly onHostWifiConnChange = (_state: number): void => {
    this.refreshHostWifiState();
    this.refreshHostWifiScans();
  };

  private readonly onHostWifiRssiChange = (_rssi: number): void => {
    this.refreshHostWifiState();
  };

  private readonly onHostLocationChange = (loc: geoLocationManager.Location): void => {
    this.handleHostLocation(loc);
  };

  attachWindow(win: window.Window): void {
    this.activeWindow = win;
    this.lastAppliedBrightness = -1;
  }

  detachWindow(win: window.Window): void {
    if (this.activeWindow === win) {
      try {
        // Restore follow-system brightness when leaving the simulator window.
        win.setWindowBrightness(-1).catch(() => {});
      } catch (_) {}
      this.activeWindow = undefined;
      this.lastAppliedBrightness = -1;
    }
  }

  /**
   * Apply a guest iOS brightness value (`0.0..=1.0`) to the HarmonyOS simulator window
   * via `window.setWindowBrightness()`. Deduplicated by sequence number and epsilon.
   */
  applyGuestBrightness(brightness: number, seq: number): void {
    if (!Number.isFinite(brightness)) {
      return;
    }
    if (seq > 0 && seq === this.lastAppliedBrightnessSeq) {
      return;
    }
    const clamped = Math.max(0.01, Math.min(1.0, brightness));
    if (this.lastAppliedBrightness >= 0 && Math.abs(clamped - this.lastAppliedBrightness) < 0.005) {
      this.lastAppliedBrightnessSeq = seq;
      return;
    }
    const win = this.activeWindow;
    if (!win) {
      return;
    }
    this.lastAppliedBrightness = clamped;
    this.lastAppliedBrightnessSeq = seq;
    win.setWindowBrightness(clamped).then(() => {
      hilog.info(DOMAIN, TAG, 'Applied guest brightness %{public}f (seq=%{public}d)', clamped, seq);
    }).catch((err: Error) => {
      hilog.warn(DOMAIN, TAG, 'setWindowBrightness failed: %{public}s', err?.message ?? String(err));
    });
  }

  /**
   * Request runtime HarmonyOS permissions for Microphone (`ohos.permission.MICROPHONE`)
   * and Bluetooth (`ohos.permission.ACCESS_BLUETOOTH`), then sample host Bluetooth state.
   */
  async requestHardwarePermissions(ctx: common.UIAbilityContext): Promise<HardwarePermissionState> {
    const perms: Array<Permissions> = [
      'ohos.permission.MICROPHONE',
      'ohos.permission.ACCESS_BLUETOOTH',
      'ohos.permission.APPROXIMATELY_LOCATION',
      'ohos.permission.LOCATION',
      'ohos.permission.CAMERA',
    ];
    try {
      const atManager = abilityAccessCtrl.createAtManager();
      const res = await atManager.requestPermissionsFromUser(ctx, perms);
      const auth = res.authResults ?? [];
      this.micGranted = auth.length > 0 && auth[0] === 0;
      this.btGranted = auth.length > 1 && auth[1] === 0;
      this.locGranted = (auth.length > 2 && auth[2] === 0) || (auth.length > 3 && auth[3] === 0);
      this.camGranted = auth.length > 4 && auth[4] === 0;
      hilog.info(DOMAIN, TAG, 'Hardware permissions: mic=%{public}s bt=%{public}s loc=%{public}s cam=%{public}s',
        String(this.micGranted), String(this.btGranted), String(this.locGranted), String(this.camGranted));
    } catch (err) {
      hilog.warn(DOMAIN, TAG, 'requestPermissionsFromUser failed: %{public}s', String(err));
    }
    this.refreshHostBluetoothState();
    return {
      microphoneGranted: this.micGranted,
      bluetoothGranted: this.btGranted,
      locationGranted: this.locGranted,
      cameraGranted: this.camGranted,
      bluetoothCbState: this.btCbState,
      bluetoothPoweredOn: this.btPoweredOn,
    };
  }

  startLocationObserver(listener: LocationFixListener): void {
    this.locListener = listener;
    if (!this.locGranted) {
      hilog.info(DOMAIN, TAG, 'Host location permission not granted; skipping LocationKit observer');
      return;
    }
    try {
      if (!geoLocationManager.isLocationEnabled()) {
        hilog.info(DOMAIN, TAG, 'Host location services disabled');
        return;
      }
    } catch (_) {}

    // Immediately deliver cached last known location if available.
    try {
      const last = geoLocationManager.getLastLocation();
      if (last && Number.isFinite(last.latitude) && Number.isFinite(last.longitude)) {
        this.handleHostLocation(last);
      }
    } catch (_) {}

    // Request a fresh fix asynchronously.
    try {
      const req: geoLocationManager.SingleLocationRequest = {
        locatingPriority: geoLocationManager.LocatingPriority.PRIORITY_LOCATING_SPEED,
        locatingTimeoutMs: 10000,
      };
      geoLocationManager.getCurrentLocation(req).then((loc: geoLocationManager.Location) => {
        this.handleHostLocation(loc);
      }).catch((err: Error) => {
        hilog.warn(DOMAIN, TAG, 'getCurrentLocation failed: %{public}s', err?.message ?? String(err));
      });
    } catch (err) {
      hilog.warn(DOMAIN, TAG, 'getCurrentLocation call error: %{public}s', String(err));
    }

    if (!this.locSubscribed) {
      try {
        const subReq: geoLocationManager.ContinuousLocationRequest = {
          interval: 15,
          locationScenario: geoLocationManager.UserActivityScenario.DAILY_LIFE_SERVICE,
        };
        geoLocationManager.on('locationChange', subReq, this.onHostLocationChange);
        this.locSubscribed = true;
      } catch (err) {
        hilog.warn(DOMAIN, TAG, 'locationChange subscribe failed: %{public}s', String(err));
      }
    }
  }

  stopLocationObserver(): void {
    this.locListener = undefined;
    if (this.locSubscribed) {
      try {
        geoLocationManager.off('locationChange', this.onHostLocationChange);
      } catch (_) {}
      this.locSubscribed = false;
    }
  }

  private handleHostLocation(loc: geoLocationManager.Location): void {
    if (!Number.isFinite(loc.latitude) || !Number.isFinite(loc.longitude)) {
      return;
    }
    const prev = this.lastFix;
    const fix: HostLocationFix = {
      latitude: loc.latitude,
      longitude: loc.longitude,
      altitude: Number.isFinite(loc.altitude) ? loc.altitude : 0,
      accuracy: Number.isFinite(loc.accuracy) && loc.accuracy > 0 ? loc.accuracy : 15,
      speed: Number.isFinite(loc.speed) ? loc.speed : 0,
      direction: Number.isFinite(loc.direction) ? loc.direction : -1,
      timestampMs: Number.isFinite(loc.timeStamp) && loc.timeStamp > 0 ? loc.timeStamp : Date.now(),
      city: prev?.city ?? '',
      state: prev?.state ?? '',
      country: prev?.country ?? '',
      countryCode: prev?.countryCode ?? '',
      subLocality: prev?.subLocality ?? '',
      street: prev?.street ?? '',
      postalCode: prev?.postalCode ?? '',
    };
    this.lastFix = fix;
    hilog.info(DOMAIN, TAG, 'Host location fix: lat=%{public}f lon=%{public}f acc=%{public}f',
      fix.latitude, fix.longitude, fix.accuracy);
    this.locListener?.(fix);

    const moved = !this.hasGeocoded ||
      Math.abs(fix.latitude - this.lastGeocodedLat) > 0.004 ||
      Math.abs(fix.longitude - this.lastGeocodedLon) > 0.004;
    if (moved) {
      this.lastGeocodedLat = fix.latitude;
      this.lastGeocodedLon = fix.longitude;
      this.hasGeocoded = true;
      try {
        if (geoLocationManager.isGeocoderAvailable()) {
          geoLocationManager.getAddressesFromLocation({
            latitude: fix.latitude,
            longitude: fix.longitude,
            maxItems: 1,
          }).then((addrs: Array<geoLocationManager.GeoAddress>) => {
            if (!addrs || addrs.length === 0) return;
            const a = addrs[0];
            const updated: HostLocationFix = {
              latitude: fix.latitude,
              longitude: fix.longitude,
              altitude: fix.altitude,
              accuracy: fix.accuracy,
              speed: fix.speed,
              direction: fix.direction,
              timestampMs: fix.timestampMs,
              city: a.locality ?? a.subAdministrativeArea ?? a.administrativeArea ?? '',
              state: a.administrativeArea ?? '',
              country: a.countryName ?? '',
              countryCode: a.countryCode ?? '',
              subLocality: a.subLocality ?? '',
              street: a.roadName ?? a.placeName ?? '',
              postalCode: a.postalCode ?? '',
            };
            this.lastFix = updated;
            hilog.info(DOMAIN, TAG, 'Host reverse geocode: city=%{public}s state=%{public}s country=%{public}s (%{public}s)',
              updated.city, updated.state, updated.country, updated.countryCode);
            this.locListener?.(updated);
          }).catch((err: Error) => {
            hilog.warn(DOMAIN, TAG, 'getAddressesFromLocation failed: %{public}s', err?.message ?? String(err));
          });
        }
      } catch (_) {}
    }
  }

  startBluetoothObserver(listener: BluetoothStateListener): void {
    this.btListener = listener;
    this.refreshHostBluetoothState();
    if (!this.btSubscribed) {
      try {
        access.on('stateChange', this.onHostBtStateChange);
        this.btSubscribed = true;
      } catch (err) {
        hilog.warn(DOMAIN, TAG, 'Bluetooth stateChange subscribe failed: %{public}s', String(err));
      }
    }
  }

  stopBluetoothObserver(): void {
    this.btListener = undefined;
    this.setBluetoothScanDemand(0);
    this.btLeAdvListener = undefined;
    this.btClassicListener = undefined;
    if (this.btSubscribed) {
      try {
        access.off('stateChange', this.onHostBtStateChange);
      } catch (_) {}
      this.btSubscribed = false;
    }
  }

  setBluetoothScanCallbacks(
    onLeAdv: BtLeAdvListener,
    onClassicDevice: BtClassicDeviceListener
  ): void {
    this.btLeAdvListener = onLeAdv;
    this.btClassicListener = onClassicDevice;
  }

  setBluetoothScanDemand(wantBits: number): void {
    const wantLe = (wantBits & 1) !== 0 && this.btGranted && this.btPoweredOn;
    const wantClassic = (wantBits & 2) !== 0 && this.btGranted && this.btPoweredOn;
    if (wantLe !== this.btLeScanning) {
      if (wantLe) {
        try {
          ble.on('BLEDeviceFind', this.onHostBleDeviceFind);
          ble.startBLEScan([], {
            interval: 500,
            dutyMode: ble.ScanDuty.SCAN_MODE_LOW_LATENCY,
            matchMode: ble.MatchMode.MATCH_MODE_AGGRESSIVE,
          });
          this.btLeScanning = true;
          hilog.info(DOMAIN, TAG, 'BLE scan started');
        } catch (err) {
          hilog.warn(DOMAIN, TAG, 'ble.startBLEScan failed: %{public}s', String(err));
        }
      } else {
        try {
          ble.stopBLEScan();
          ble.off('BLEDeviceFind', this.onHostBleDeviceFind);
        } catch (_) {}
        this.btLeScanning = false;
        hilog.info(DOMAIN, TAG, 'BLE scan stopped');
      }
    }
    if (wantClassic !== this.btClassicScanning) {
      if (wantClassic) {
        let subscribed = false;
        try {
          connection.on('discoveryResult', this.onHostClassicDiscovery);
          subscribed = true;
        } catch (_) {
          try {
            connection.on('bluetoothDeviceFind', this.onHostClassicDeviceFindFallback);
            subscribed = true;
          } catch (err2) {
            hilog.warn(DOMAIN, TAG, 'classic discovery subscribe failed: %{public}s', String(err2));
          }
        }
        if (subscribed) {
          try {
            connection.startBluetoothDiscovery();
            this.btClassicScanning = true;
            hilog.info(DOMAIN, TAG, 'Classic Bluetooth discovery started');
          } catch (err) {
            hilog.warn(DOMAIN, TAG, 'startBluetoothDiscovery failed: %{public}s', String(err));
          }
        }
      } else {
        try {
          connection.stopBluetoothDiscovery();
        } catch (_) {}
        try {
          connection.off('discoveryResult', this.onHostClassicDiscovery);
        } catch (_) {}
        try {
          connection.off('bluetoothDeviceFind', this.onHostClassicDeviceFindFallback);
        } catch (_) {}
        this.btClassicScanning = false;
        hilog.info(DOMAIN, TAG, 'Classic Bluetooth discovery stopped');
      }
    }
  }

  private mapWifiSecurity(secType: number): number {
    switch (secType) {
      case wifiManager.WifiSecurityType.WIFI_SEC_TYPE_OPEN:
        return 1; // SEC_OPEN
      case wifiManager.WifiSecurityType.WIFI_SEC_TYPE_WEP:
        return 2; // SEC_WEP
      case wifiManager.WifiSecurityType.WIFI_SEC_TYPE_PSK:
        return 3; // SEC_WPA2_PSK
      case wifiManager.WifiSecurityType.WIFI_SEC_TYPE_SAE:
        return 4; // SEC_WPA3_SAE
      case wifiManager.WifiSecurityType.WIFI_SEC_TYPE_EAP:
      case wifiManager.WifiSecurityType.WIFI_SEC_TYPE_EAP_SUITE_B:
        return 5; // SEC_EAP
      default:
        return 3;
    }
  }

  startWifiObserver(onReport: WifiReportListener, onScanLines: WifiScanLinesListener): void {
    this.wifiReportListener = onReport;
    this.wifiScanListener = onScanLines;
    this.refreshHostWifiState();
    this.refreshHostWifiScans();
    this.triggerWifiScanIfAllowed(false);
    if (!this.wifiSubscribed) {
      try {
        wifiManager.on('wifiStateChange', this.onHostWifiStateChange);
      } catch (err) {
        hilog.warn(DOMAIN, TAG, 'wifiStateChange subscribe failed: %{public}s', String(err));
      }
      try {
        wifiManager.on('wifiConnectionChange', this.onHostWifiConnChange);
      } catch (err) {
        hilog.warn(DOMAIN, TAG, 'wifiConnectionChange subscribe failed: %{public}s', String(err));
      }
      try {
        wifiManager.on('wifiRssiChange', this.onHostWifiRssiChange);
      } catch (err) {
        hilog.warn(DOMAIN, TAG, 'wifiRssiChange subscribe failed: %{public}s', String(err));
      }
      this.wifiSubscribed = true;
    }
  }

  stopWifiObserver(): void {
    this.wifiReportListener = undefined;
    this.wifiScanListener = undefined;
    if (this.wifiSubscribed) {
      try {
        wifiManager.off('wifiStateChange', this.onHostWifiStateChange);
      } catch (_) {}
      try {
        wifiManager.off('wifiConnectionChange', this.onHostWifiConnChange);
      } catch (_) {}
      try {
        wifiManager.off('wifiRssiChange', this.onHostWifiRssiChange);
      } catch (_) {}
      this.wifiSubscribed = false;
    }
  }

  refreshHostWifiState(): void {
    let powered = false;
    try {
      powered = wifiManager.isWifiActive();
    } catch (err) {
      hilog.warn(DOMAIN, TAG, 'wifiManager.isWifiActive failed: %{public}s', String(err));
      return;
    }
    let associated = false;
    let rssi = -55;
    let frequency = 5180;
    let linkSpeed = 0;
    let security = 0;
    let ssid = '';
    let bssid = '';
    if (powered) {
      try {
        const info = wifiManager.getLinkedInfoSync();
        associated = info.connState === wifiManager.ConnState.CONNECTED;
        if (associated) {
          rssi = Number.isFinite(info.rssi) ? info.rssi : -55;
          frequency = Number.isFinite(info.frequency) && info.frequency > 0 ? info.frequency : 5180;
          linkSpeed = Number.isFinite(info.linkSpeed) && info.linkSpeed > 0 ? info.linkSpeed : 0;
          ssid = info.ssid ?? '';
          bssid = info.bssid ?? '';
          security = 3;
        }
      } catch (err) {
        hilog.warn(DOMAIN, TAG, 'wifiManager.getLinkedInfoSync failed: %{public}s', String(err));
      }
    }
    this.wifiReportListener?.({
      powered,
      associated,
      rssi,
      frequency,
      linkSpeed,
      security,
      ssid,
      bssid,
    });
  }

  refreshHostWifiScans(): void {
    try {
      if (!wifiManager.isWifiActive()) {
        this.wifiScanListener?.('');
        return;
      }
      const list = wifiManager.getScanInfoList();
      const lines: Array<string> = [];
      for (let i = 0; i < list.length && lines.length < 64; i++) {
        const ap = list[i];
        const cleanSsid = (ap.ssid ?? '').replace(/[\t\r\n]/g, ' ').trim();
        if (cleanSsid.length === 0) {
          continue;
        }
        const rssi = Math.round(Number.isFinite(ap.rssi) ? ap.rssi : -70);
        const freq = Math.round(Number.isFinite(ap.frequency) && ap.frequency > 0 ? ap.frequency : 2437);
        const sec = this.mapWifiSecurity(ap.securityType);
        const bssid = ap.bssid ?? '00:00:00:00:00:00';
        lines.push(`${rssi}\t${freq}\t${sec}\t${bssid}\t${cleanSsid}`);
      }
      hilog.info(DOMAIN, TAG, 'Host Wi-Fi scan list count=%{public}d', lines.length);
      this.wifiScanListener?.(lines.join('\n'));
    } catch (err) {
      hilog.warn(DOMAIN, TAG, 'wifiManager.getScanInfoList failed: %{public}s', String(err));
    }
  }

  triggerWifiScanIfAllowed(forceRefreshAfter: boolean): void {
    const now = Date.now();
    // Respect HarmonyOS foreground Wi-Fi scan quota (~4 scans / 2 minutes).
    if (this.lastWifiScanMs > 0 && now - this.lastWifiScanMs < 32000) {
      if (forceRefreshAfter) {
        this.refreshHostWifiScans();
      }
      return;
    }
    this.lastWifiScanMs = now;
    try {
      if (wifiManager.isWifiActive()) {
        wifiManager.startScan();
      }
    } catch (err) {
      hilog.warn(DOMAIN, TAG, 'wifiManager.startScan failed: %{public}s', String(err));
    }
    setTimeout(() => {
      this.refreshHostWifiScans();
    }, 2500);
  }

  refreshHostBluetoothState(): void {
    try {
      const st = access.getState();
      this.updateBluetoothFromHostState(st);
      return;
    } catch (err) {
      hilog.warn(DOMAIN, TAG, 'access.getState failed: %{public}s', String(err));
    }
    if (!this.btGranted) {
      this.btCbState = CB_STATE_UNAUTHORIZED;
      this.btPoweredOn = false;
      this.btListener?.(this.btCbState, this.btPoweredOn);
      return;
    }
    // Fallback to PoweredOn virtual controller when host query is unavailable.
    this.btCbState = CB_STATE_POWERED_ON;
    this.btPoweredOn = true;
    this.btListener?.(this.btCbState, this.btPoweredOn);
  }

  private updateBluetoothFromHostState(state: access.BluetoothState): void {
    const poweredOn =
      state === access.BluetoothState.STATE_ON ||
      state === access.BluetoothState.STATE_BLE_ON;
    this.btPoweredOn = poweredOn;
    if (poweredOn) {
      this.btCbState = CB_STATE_POWERED_ON;
    } else if (
      state === access.BluetoothState.STATE_TURNING_ON ||
      state === access.BluetoothState.STATE_BLE_TURNING_ON ||
      state === access.BluetoothState.STATE_TURNING_OFF ||
      state === access.BluetoothState.STATE_BLE_TURNING_OFF
    ) {
      this.btCbState = CB_STATE_RESETTING;
    } else {
      this.btCbState = CB_STATE_POWERED_OFF;
    }
    this.btListener?.(this.btCbState, this.btPoweredOn);
  }
}

export const simulatorHardwareBridge = new SimulatorHardwareBridgeImpl();
