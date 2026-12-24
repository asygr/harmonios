import { http } from '@kit.NetworkKit';
import { hilog } from '@kit.PerformanceAnalysisKit';

const IPSW_LOG_DOMAIN = 0x0001;
const IPSW_LOG_TAG = 'IpswCatalog';

export interface IpswDevicePreset {
  identifier: string;
  label: string;
  rangeHint: string;
  archNote: string;
}

export interface IpswFirmwareItem {
  identifier: string;
  deviceName: string;
  version: string;
  buildId: string;
  filesize: number;
  url: string;
  signed: boolean;
  releaseDate: string;
  verified: boolean;
}

export interface IpswFetchResult {
  items: IpswFirmwareItem[];
  fromNetwork: boolean;
  error?: string;
}

interface IpswApiFirmwareRaw {
  identifier?: string;
  version?: string;
  buildid?: string;
  filesize?: number;
  url?: string;
  signed?: boolean;
  releasedate?: string;
}

interface IpswApiDeviceRaw {
  name?: string;
  identifier?: string;
  firmwares?: IpswApiFirmwareRaw[];
}

interface AppleDbLinkRaw {
  url?: string;
  preferred?: boolean;
}

interface AppleDbSourceRaw {
  type?: string;
  deviceMap?: string[];
  links?: AppleDbLinkRaw[];
  size?: number;
}

interface AppleDbRowRaw {
  version?: string;
  build?: string;
  released?: string;
  beta?: boolean;
  rc?: boolean;
  signed?: boolean | string[];
  sources?: AppleDbSourceRaw[];
}

export const IPSW_DEVICE_PRESETS: IpswDevicePreset[] = [
  {
    identifier: 'Watch7,1',
    label: 'Apple Watch S9',
    rangeHint: 'watchOS 10 – 27.2',
    archNote: 'arm64e · 实验性'
  },
  {
    identifier: 'iPad14,1',
    label: 'iPad mini 6',
    rangeHint: 'iPadOS 15 – 27.x',
    archNote: 'arm64e · Cryptex1'
  },
  {
    identifier: 'iPhone14,8',
    label: 'iPhone 14 Plus',
    rangeHint: 'iOS 16.0 – 27.3',
    archNote: 'arm64e · Cryptex1'
  },
  {
    identifier: 'iPhone19,4',
    label: 'iPhone Duo',
    rangeHint: 'iOS 27.1 – 27.3.1',
    archNote: 'arm64e · 折叠双屏'
  },
  {
    identifier: 'iPhone12,1',
    label: 'iPhone 11',
    rangeHint: 'iOS 13.0 – 27.x',
    archNote: 'arm64e'
  },
  {
    identifier: 'iPhone10,1',
    label: 'iPhone 8',
    rangeHint: 'iOS 11.0 – 16.7',
    archNote: 'arm64'
  },
  {
    identifier: 'iPhone6,1',
    label: 'iPhone 5s',
    rangeHint: 'iOS 7.0.1 – 12.5',
    archNote: 'arm64 · 最老'
  }
];

export const VERIFIED_IPSW_BUILD = '24C69';
export const VERIFIED_WATCH_BUILD = '24S118';

export const FALLBACK_IPSW_FIRMWARES: IpswFirmwareItem[] = [
  {
    identifier: 'iPhone14,8',
    deviceName: 'iPhone 14 Plus',
    version: '27.3',
    buildId: '24C69',
    filesize: 11637652488,
    url: 'https://updates.cdn-apple.com/2026FallFCS/b7ee7ad4-0319-44db-97b7-fdb37260f630/iPhone14,8_27.3_24C69_Restore.ipsw',
    signed: true,
    releaseDate: '',
    verified: true
  },
  {
    identifier: 'iPhone19,4',
    deviceName: 'iPhone Duo',
    version: '27.3',
    buildId: '24C69',
    filesize: 14397793469,
    url: 'https://updates.cdn-apple.com/2026FallFCS/93115af1-9373-4350-9831-bb3913739d1a/iPhone19,4_27.3_24C69_Restore.ipsw',
    signed: true,
    releaseDate: '',
    verified: false
  },
  {
    identifier: 'iPhone19,4',
    deviceName: 'iPhone Duo',
    version: '27.3.1',
    buildId: '24C101',
    filesize: 14257948877,
    url: 'https://updates.cdn-apple.com/2026FallFCS/846e696e-ebd5-4bd7-8099-b33c9361b3a7/iPhone19,4_27.3.1_24C101_Restore.ipsw',
    signed: true,
    releaseDate: '',
    verified: false
  },
  {
    identifier: 'iPhone19,4',
    deviceName: 'iPhone Duo',
    version: '27.1',
    buildId: '24A94425',
    filesize: 12724731538,
    url: 'https://updates.cdn-apple.com/2026FallFCS/3f41a447-d8a6-48ae-83ae-056a64f57fd4/iPhone19,4_27.1_24A94425_Restore.ipsw',
    signed: false,
    releaseDate: '2026-10-21',
    verified: false
  },
  {
    identifier: 'iPhone14,8',
    deviceName: 'iPhone 14 Plus',
    version: '27.2.1',
    buildId: '24B156',
    filesize: 11434857900,
    url: 'https://updates.cdn-apple.com/2026FallFCS/0ec03e65-d2f4-4a62-9710-32e28e126e60/iPhone14,8_27.2.1_24B156_Restore.ipsw',
    signed: true,
    releaseDate: '',
    verified: false
  },
  {
    identifier: 'iPhone14,8',
    deviceName: 'iPhone 14 Plus',
    version: '27.0',
    buildId: '24A437',
    filesize: 11231660298,
    url: 'https://updates.cdn-apple.com/2026FallFCS/5a9846a4-a676-4a3a-baa3-e8aa88bbe6bc/iPhone14,8_27.0_24A437_Restore.ipsw',
    signed: false,
    releaseDate: '',
    verified: false
  },
  {
    identifier: 'iPhone14,8',
    deviceName: 'iPhone 14 Plus',
    version: '26.6.2',
    buildId: '23G90',
    filesize: 10411478703,
    url: 'https://updates.cdn-apple.com/2026SummerFCS/1fa3c503-6bfd-488f-a0fa-3a198d774d6c/iPhone14,8_26.6.2_23G90_Restore.ipsw',
    signed: false,
    releaseDate: '',
    verified: false
  },
  {
    identifier: 'iPhone14,8',
    deviceName: 'iPhone 14 Plus',
    version: '16.0',
    buildId: '20A362',
    filesize: 6490466097,
    url: 'https://updates.cdn-apple.com/2022FallFCS/fullrestores/012-65986/B306D707-B9DA-441C-BF15-1C6FB73E76C5/iPhone14,8_16.0_20A362_Restore.ipsw',
    signed: false,
    releaseDate: '',
    verified: false
  }
];

export const FALLBACK_WATCH_FIRMWARES: IpswFirmwareItem[] = [
  {
    identifier: 'Watch7,1',
    deviceName: 'Apple Watch Series 9',
    version: '27.2',
    buildId: '24S118',
    filesize: 5578255034,
    url: 'https://updates.cdn-apple.com/2026FallFCS/fullrestores/142-48899/8300757E-0764-4393-ACB8-F3B486BF7D19/Watch7,1_27.2_24S118_Restore.ipsw',
    signed: true,
    releaseDate: '2026-10-26',
    verified: true
  },
  {
    identifier: 'Watch7,1',
    deviceName: 'Apple Watch Series 9',
    version: '27.2.1',
    buildId: '24S132',
    filesize: 5578286131,
    url: 'https://updates.cdn-apple.com/2026FallFCS/fullrestores/142-53761/9EE41FE4-7377-47CF-B3BD-8F1912DE1479/Watch7,1_27.2.1_24S132_Restore.ipsw',
    signed: true,
    releaseDate: '2026-11-09',
    verified: false
  },
  {
    identifier: 'Watch7,1',
    deviceName: 'Apple Watch Series 9',
    version: '27.0.1',
    buildId: '24R365',
    filesize: 5471940593,
    url: 'https://updates.cdn-apple.com/2026FallFCS/fullrestores/142-27829/5440F73E-FDC5-45B1-BD14-E6B7E9CB3F3E/Watch7,1_27.0.1_24R365_Restore.ipsw',
    signed: false,
    releaseDate: '2026-09-28',
    verified: false
  },
  {
    identifier: 'Watch7,1',
    deviceName: 'Apple Watch Series 9',
    version: '27.0',
    buildId: '24R364',
    filesize: 5476127483,
    url: 'https://updates.cdn-apple.com/2026FallFCS/fullrestores/072-91564/2DDD3D28-3FB9-496D-B7B9-3B5957C8B0A7/Watch7,1_27.0_24R364_Restore.ipsw',
    signed: false,
    releaseDate: '2026-09-14',
    verified: false
  },
  {
    identifier: 'Watch7,1',
    deviceName: 'Apple Watch Series 9',
    version: '26.6',
    buildId: '23U67',
    filesize: 6869377202,
    url: 'https://updates.cdn-apple.com/2026SummerFCS/fullrestores/122-17340/48ACA9C4-865F-40BF-8EEF-3E625087B5DC/Watch7,1_26.6_23U67_Restore.ipsw',
    signed: false,
    releaseDate: '2026-07-27',
    verified: false
  },
  {
    identifier: 'Watch7,1',
    deviceName: 'Apple Watch Series 9',
    version: '26.5',
    buildId: '23T570',
    filesize: 6869184190,
    url: 'https://updates.cdn-apple.com/2026SpringFCS/fullrestores/047-36412/08D4C597-9305-4BA1-9A07-9258245F8067/Watch7,1_26.5_23T570_Restore.ipsw',
    signed: false,
    releaseDate: '2026-05-11',
    verified: false
  },
  {
    identifier: 'Watch7,1',
    deviceName: 'Apple Watch Series 9',
    version: '26.4',
    buildId: '23T240',
    filesize: 6873169577,
    url: 'https://updates.cdn-apple.com/2026SpringFCS/fullrestores/122-05334/3D708E89-2990-4206-B85C-E9D5ED181F6D/Watch7,1_26.4_23T240_Restore.ipsw',
    signed: false,
    releaseDate: '2026-03-24',
    verified: false
  },
  {
    identifier: 'Watch7,1',
    deviceName: 'Apple Watch Series 9',
    version: '26.3',
    buildId: '23S620',
    filesize: 6661702965,
    url: 'https://updates.cdn-apple.com/2026WinterFCS/fullrestores/082-56636/C21B6B95-9F3E-417A-B40A-23A03418A15A/Watch7,1_26.3_23S620_Restore.ipsw',
    signed: false,
    releaseDate: '2026-02-11',
    verified: false
  },
  {
    identifier: 'Watch7,1',
    deviceName: 'Apple Watch Series 9',
    version: '10.0.2',
    buildId: '21R371',
    filesize: 3681040564,
    url: 'https://updates.cdn-apple.com/2023FallFCS/fullrestores/042-63837/379C0759-B5FD-4D25-BD18-3C1155C8E08D/Watch7,1_10.0.2_21R371_Restore.ipsw',
    signed: false,
    releaseDate: '2023-09-26',
    verified: false
  },
  {
    identifier: 'Watch7,1',
    deviceName: 'Apple Watch Series 9',
    version: '10.0.1',
    buildId: '21R360',
    filesize: 3670615216,
    url: 'https://updates.cdn-apple.com/2023FallFCS/fullrestores/042-57974/6E0E8F02-7D55-4BA3-86EB-7102329C291B/Watch7,1_10.0.1_21R360_Restore.ipsw',
    signed: false,
    releaseDate: '2023-09-21',
    verified: false
  }
];

export const DEFAULT_IPSW_FIRMWARE: IpswFirmwareItem = FALLBACK_IPSW_FIRMWARES[0]; // iOS 27.3 (24C69)
export const DEFAULT_WATCH_FIRMWARE: IpswFirmwareItem = FALLBACK_WATCH_FIRMWARES[0]; // watchOS 27.2 (24S118)

function ipswPrefixForOs(osType: string): string {
  return osType === 'watch' ? 'Watch' : (osType === 'ipados' ? 'iPad' : 'iPhone');
}

export function resolveIpswDeviceId(osType: string, deviceModel: string): string {
  const trimmed = deviceModel.trim();
  if (trimmed.length > 0 && IPSW_DEVICE_PRESETS.some((p) => p.identifier === trimmed)) {
    return trimmed;
  }
  const prefix = ipswPrefixForOs(osType);
  const fallback = IPSW_DEVICE_PRESETS.find((p) => p.identifier.startsWith(prefix));
  return fallback ? fallback.identifier : IPSW_DEVICE_PRESETS[0].identifier;
}

export function getFallbackFirmwares(deviceId: string): IpswFirmwareItem[] {
  if (deviceId.startsWith('Watch')) {
    return FALLBACK_WATCH_FIRMWARES;
  }
  return FALLBACK_IPSW_FIRMWARES.filter((f) => f.identifier === deviceId);
}

export function resolvePreferredFirmware(deviceId: string, preferredBuild?: string): IpswFirmwareItem | undefined {
  const list = getFallbackFirmwares(deviceId);
  if (list.length === 0) {
    return undefined;
  }
  if (preferredBuild && preferredBuild.length > 0) {
    const exact = list.find((f) => f.buildId === preferredBuild);
    if (exact) {
      return exact;
    }
  }
  return list.find((f) => f.signed) ?? list[0];
}

const catalogCache: Map<string, IpswFirmwareItem[]> = new Map();

export function extractIpswFilename(url: string): string {
  const idx = url.lastIndexOf('/');
  if (idx >= 0 && idx + 1 < url.length) {
    return url.substring(idx + 1);
  }
  return url;
}

export function formatIpswSize(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) {
    return '';
  }
  const gb = bytes / (1024 * 1024 * 1024);
  if (gb >= 1) {
    return `${gb.toFixed(1)} GB`;
  }
  const mb = bytes / (1024 * 1024);
  return `${Math.round(mb)} MB`;
}

export function formatIpswOsName(identifier: string): string {
  if (identifier.startsWith('Watch')) {
    return 'watchOS';
  }
  if (identifier.startsWith('iPad')) {
    return 'iPadOS';
  }
  return 'iOS';
}

export function formatIpswTitle(item: IpswFirmwareItem): string {
  return `${formatIpswOsName(item.identifier)} ${item.version} (${item.buildId}) · ${item.deviceName}`;
}

function formatHttpError(err: Object | Error | string | number | undefined): string {
  if (err === undefined || err === null) {
    return 'Unknown error';
  }
  if (err instanceof Error) {
    return err.message || String(err);
  }
  if (typeof err === 'string' || typeof err === 'number') {
    return String(err);
  }
  try {
    const rec = err as Record<string, Object | undefined>;
    const code = rec['code'];
    const msg = rec['message'];
    if (code !== undefined || msg !== undefined) {
      return `code=${String(code ?? '')} ${String(msg ?? '')}`.trim();
    }
    return JSON.stringify(err);
  } catch {
    return String(err);
  }
}

async function fetchWatchFirmwaresFromAppleDb(identifier: string): Promise<IpswFirmwareItem[]> {
  const req = http.createHttp();
  try {
    const resp = await req.request(
      'https://api.appledb.dev/ios/watchOS/main.json',
      {
        method: http.RequestMethod.GET,
        expectDataType: http.HttpDataType.STRING,
        usingProtocol: http.HttpProtocol.HTTP1_1,
        maxLimit: 10 * 1024 * 1024,
        connectTimeout: 15000,
        readTimeout: 60000,
        header: {
          'Accept': 'application/json',
          'Accept-Encoding': 'gzip'
        }
      }
    );
    if (resp.responseCode < 200 || resp.responseCode >= 300) {
      throw new Error(`HTTP ${resp.responseCode}`);
    }
    const rawText = typeof resp.result === 'string' ? resp.result : String(resp.result);
    hilog.info(
      IPSW_LOG_DOMAIN,
      IPSW_LOG_TAG,
      'watchOS raw resp code=%{public}d len=%{public}d head=%{public}s',
      resp.responseCode,
      rawText.length,
      rawText.substring(0, 24)
    );
    const rows = JSON.parse(rawText) as AppleDbRowRaw[];
    if (!Array.isArray(rows)) {
      throw new Error('Invalid watchOS catalog payload');
    }
    const preset = IPSW_DEVICE_PRESETS.find((p) => p.identifier === identifier);
    const deviceName = preset ? preset.label : identifier;
    const seen = new Set<string>();
    const items: IpswFirmwareItem[] = [];
    for (let i = 0; i < rows.length; i++) {
      const row = rows[i];
      if (!row || !row.version || !row.build || row.beta === true || row.rc === true) {
        continue;
      }
      if (row.version.includes('RC') || row.version.toLowerCase().includes('beta') || seen.has(row.build)) {
        continue;
      }
      const sources = Array.isArray(row.sources) ? row.sources : [];
      let foundUrl = '';
      let foundSize = 0;
      for (let s = 0; s < sources.length; s++) {
        const src = sources[s];
        if (!src || src.type !== 'ipsw' || !Array.isArray(src.deviceMap) || !src.deviceMap.includes(identifier)) {
          continue;
        }
        const links = Array.isArray(src.links) ? src.links : [];
        for (let l = 0; l < links.length; l++) {
          const lnk = links[l];
          const u = lnk?.url || '';
          if (u.startsWith('https://') && u.endsWith('.ipsw')) {
            foundUrl = u;
            foundSize = typeof src.size === 'number' ? src.size : 0;
            if (lnk?.preferred) {
              break;
            }
          }
        }
        if (foundUrl) {
          break;
        }
      }
      if (!foundUrl) {
        continue;
      }
      seen.add(row.build);
      const isSigned = row.signed === true || (Array.isArray(row.signed) && row.signed.includes(identifier));
      items.push({
        identifier: identifier,
        deviceName: deviceName,
        version: row.version,
        buildId: row.build,
        filesize: foundSize,
        url: foundUrl,
        signed: isSigned,
        releaseDate: row.released ? row.released.substring(0, 10) : '',
        verified: identifier === 'Watch7,1' && row.build === VERIFIED_WATCH_BUILD
      });
    }
    items.sort((a, b) => b.releaseDate.localeCompare(a.releaseDate));
    if (items.length === 0) {
      throw new Error('Empty watchOS firmware list');
    }
    hilog.info(IPSW_LOG_DOMAIN, IPSW_LOG_TAG, 'Fetched %{public}d watchOS items for %{public}s', items.length, identifier);
    return items;
  } finally {
    req.destroy();
  }
}

export async function fetchIpswFirmwares(
  identifier: string,
  forceRefresh: boolean = false
): Promise<IpswFetchResult> {
  if (!forceRefresh) {
    const cached = catalogCache.get(identifier);
    if (cached && cached.length > 0) {
      return { items: cached, fromNetwork: true };
    }
  }
  if (identifier.startsWith('Watch')) {
    try {
      const items = await fetchWatchFirmwaresFromAppleDb(identifier);
      catalogCache.set(identifier, items);
      return { items: items, fromNetwork: true };
    } catch (err) {
      const msg = formatHttpError(err as Object);
      hilog.warn(IPSW_LOG_DOMAIN, IPSW_LOG_TAG, 'watchOS fetch failed for %{public}s: %{public}s', identifier, msg);
      const fallback = identifier === 'Watch7,1' ? FALLBACK_WATCH_FIRMWARES : [];
      return {
        items: fallback,
        fromNetwork: false,
        error: msg
      };
    }
  }
  const req = http.createHttp();
  try {
    const resp = await req.request(
      `https://api.ipsw.me/v4/device/${encodeURIComponent(identifier)}?type=ipsw`,
      {
        method: http.RequestMethod.GET,
        expectDataType: http.HttpDataType.STRING,
        usingProtocol: http.HttpProtocol.HTTP1_1,
        maxLimit: 10 * 1024 * 1024,
        connectTimeout: 10000,
        readTimeout: 15000,
        header: {
          'Accept': 'application/json'
        }
      }
    );
    if (resp.responseCode < 200 || resp.responseCode >= 300) {
      throw new Error(`HTTP ${resp.responseCode}`);
    }
    const rawText = typeof resp.result === 'string' ? resp.result : String(resp.result);
    const parsed = JSON.parse(rawText) as IpswApiDeviceRaw;
    const deviceName = parsed.name || identifier;
    const rawList = Array.isArray(parsed.firmwares) ? parsed.firmwares : [];
    const items: IpswFirmwareItem[] = [];
    for (let i = 0; i < rawList.length; i++) {
      const f = rawList[i];
      if (!f.url || !f.version || !f.buildid) {
        continue;
      }
      if (!f.url.startsWith('https://')) {
        continue;
      }
      items.push({
        identifier: f.identifier || identifier,
        deviceName: deviceName,
        version: f.version,
        buildId: f.buildid,
        filesize: typeof f.filesize === 'number' ? f.filesize : 0,
        url: f.url,
        signed: f.signed === true,
        releaseDate: f.releasedate ? f.releasedate.substring(0, 10) : '',
        verified: (f.identifier || identifier) === 'iPhone14,8' && f.buildid === VERIFIED_IPSW_BUILD
      });
    }
    if (items.length === 0) {
      throw new Error('Empty firmware list');
    }
    catalogCache.set(identifier, items);
    return { items: items, fromNetwork: true };
  } catch (err) {
    const msg = formatHttpError(err as Object);
    hilog.warn(IPSW_LOG_DOMAIN, IPSW_LOG_TAG, 'ipsw fetch failed for %{public}s: %{public}s', identifier, msg);
    const fallback = identifier === 'iPhone14,8'
      ? FALLBACK_IPSW_FIRMWARES
      : identifier === 'Watch7,1'
        ? FALLBACK_WATCH_FIRMWARES
        : [];
    return {
      items: fallback,
      fromNetwork: false,
      error: msg
    };
  } finally {
    req.destroy();
  }
}
