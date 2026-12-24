export type DeviceCategory = 'iphone' | 'ipad' | 'watch';

export interface DevicePreset {
  model: string;
  name: string;
  category: DeviceCategory;
  width: number;
  height: number;
  ppi: number;
  displayTag: 'island' | 'notch' | 'home' | 'pad' | 'watch' | 'duo';
  innerWidth?: number;
  innerHeight?: number;
  innerPpi?: number;
  genOrder: number; // higher = newer generation
}

export interface RankedDevicePreset {
  preset: DevicePreset;
  recommended: boolean;
  ratioDiff: number;
  aspectLabel: string;
}

export const DEFAULT_DEVICE_MODEL = 'iPhone15,3';

export const DEVICE_PRESETS: DevicePreset[] = [
  // iPhone Duo (foldable)
  { model: 'iPhone19,4', name: 'iPhone Duo', category: 'iphone', width: 1398, height: 2034, ppi: 460, innerWidth: 2007, innerHeight: 2853, innerPpi: 460, displayTag: 'duo', genOrder: 194 },
  // iPhone 17 series (2025)
  { model: 'iPhone18,2', name: 'iPhone 17 Pro Max', category: 'iphone', width: 1320, height: 2868, ppi: 460, displayTag: 'island', genOrder: 172 },
  { model: 'iPhone18,1', name: 'iPhone 17 Pro', category: 'iphone', width: 1206, height: 2622, ppi: 460, displayTag: 'island', genOrder: 171 },
  // iPhone 16 series (2024)
  { model: 'iPhone17,2', name: 'iPhone 16 Pro Max', category: 'iphone', width: 1320, height: 2868, ppi: 460, displayTag: 'island', genOrder: 164 },
  { model: 'iPhone17,1', name: 'iPhone 16 Pro', category: 'iphone', width: 1206, height: 2622, ppi: 460, displayTag: 'island', genOrder: 163 },
  { model: 'iPhone17,4', name: 'iPhone 16 Plus', category: 'iphone', width: 1290, height: 2796, ppi: 460, displayTag: 'island', genOrder: 162 },
  { model: 'iPhone17,3', name: 'iPhone 16', category: 'iphone', width: 1179, height: 2556, ppi: 460, displayTag: 'island', genOrder: 161 },
  // iPhone 15 series (2023)
  { model: 'iPhone16,2', name: 'iPhone 15 Pro Max', category: 'iphone', width: 1290, height: 2796, ppi: 460, displayTag: 'island', genOrder: 154 },
  { model: 'iPhone16,1', name: 'iPhone 15 Pro', category: 'iphone', width: 1179, height: 2556, ppi: 460, displayTag: 'island', genOrder: 153 },
  { model: 'iPhone15,5', name: 'iPhone 15 Plus', category: 'iphone', width: 1290, height: 2796, ppi: 460, displayTag: 'island', genOrder: 152 },
  { model: 'iPhone15,4', name: 'iPhone 15', category: 'iphone', width: 1179, height: 2556, ppi: 460, displayTag: 'island', genOrder: 151 },
  // iPhone 14 series (2022)
  { model: 'iPhone15,3', name: 'iPhone 14 Pro Max', category: 'iphone', width: 1290, height: 2796, ppi: 460, displayTag: 'island', genOrder: 144 },
  { model: 'iPhone15,2', name: 'iPhone 14 Pro', category: 'iphone', width: 1179, height: 2556, ppi: 460, displayTag: 'island', genOrder: 143 },
  { model: 'iPhone14,8', name: 'iPhone 14 Plus', category: 'iphone', width: 1284, height: 2778, ppi: 458, displayTag: 'notch', genOrder: 142 },
  { model: 'iPhone14,7', name: 'iPhone 14', category: 'iphone', width: 1170, height: 2532, ppi: 460, displayTag: 'notch', genOrder: 141 },
  // iPhone 13 series (2021)
  { model: 'iPhone14,3', name: 'iPhone 13 Pro Max', category: 'iphone', width: 1284, height: 2778, ppi: 458, displayTag: 'notch', genOrder: 134 },
  { model: 'iPhone14,2', name: 'iPhone 13 Pro', category: 'iphone', width: 1170, height: 2532, ppi: 460, displayTag: 'notch', genOrder: 133 },
  { model: 'iPhone14,5', name: 'iPhone 13', category: 'iphone', width: 1170, height: 2532, ppi: 460, displayTag: 'notch', genOrder: 132 },
  { model: 'iPhone14,4', name: 'iPhone 13 mini', category: 'iphone', width: 1080, height: 2340, ppi: 476, displayTag: 'notch', genOrder: 131 },
  // iPhone SE 3 (2022)
  { model: 'iPhone14,6', name: 'iPhone SE (3rd gen)', category: 'iphone', width: 750, height: 1334, ppi: 326, displayTag: 'home', genOrder: 125 },
  // iPhone 12 series (2020)
  { model: 'iPhone13,4', name: 'iPhone 12 Pro Max', category: 'iphone', width: 1284, height: 2778, ppi: 458, displayTag: 'notch', genOrder: 124 },
  { model: 'iPhone13,2', name: 'iPhone 12', category: 'iphone', width: 1170, height: 2532, ppi: 460, displayTag: 'notch', genOrder: 122 },
  // iPhone 11 series (2019)
  { model: 'iPhone12,5', name: 'iPhone 11 Pro Max', category: 'iphone', width: 1242, height: 2688, ppi: 458, displayTag: 'notch', genOrder: 114 },
  { model: 'iPhone12,1', name: 'iPhone 11', category: 'iphone', width: 828, height: 1792, ppi: 326, displayTag: 'notch', genOrder: 111 },

  // iPad series (newest -> oldest)
  { model: 'iPad16,5', name: 'iPad Pro 13" (M4)', category: 'ipad', width: 2064, height: 2752, ppi: 264, displayTag: 'pad', genOrder: 244 },
  { model: 'iPad16,3', name: 'iPad Pro 11" (M4)', category: 'ipad', width: 1668, height: 2420, ppi: 264, displayTag: 'pad', genOrder: 243 },
  { model: 'iPad14,10', name: 'iPad Air 13" (M2)', category: 'ipad', width: 2048, height: 2732, ppi: 264, displayTag: 'pad', genOrder: 242 },
  { model: 'iPad14,8', name: 'iPad Air 11" (M2)', category: 'ipad', width: 1640, height: 2360, ppi: 264, displayTag: 'pad', genOrder: 241 },
  { model: 'iPad16,1', name: 'iPad mini (A17 Pro)', category: 'ipad', width: 1488, height: 2266, ppi: 326, displayTag: 'pad', genOrder: 240 },
  { model: 'iPad13,18', name: 'iPad (10th gen)', category: 'ipad', width: 1640, height: 2360, ppi: 264, displayTag: 'pad', genOrder: 221 },

  // Apple Watch series (experimental watchOS support)
  { model: 'Watch7,5', name: 'Apple Watch Ultra 2', category: 'watch', width: 410, height: 502, ppi: 338, displayTag: 'watch', genOrder: 309 },
  { model: 'Watch7,2', name: 'Apple Watch Series 9 (45mm)', category: 'watch', width: 396, height: 484, ppi: 326, displayTag: 'watch', genOrder: 308 },
  { model: 'Watch7,1', name: 'Apple Watch Series 9 (41mm)', category: 'watch', width: 352, height: 430, ppi: 326, displayTag: 'watch', genOrder: 307 },
];

export function findDevicePreset(model: string): DevicePreset {
  const target = model && model.trim().length > 0 ? model.trim() : DEFAULT_DEVICE_MODEL;
  for (const p of DEVICE_PRESETS) {
    if (p.model === target) {
      return p;
    }
  }
  return DEVICE_PRESETS.find((p) => p.model === DEFAULT_DEVICE_MODEL) ?? DEVICE_PRESETS[0];
}

export function formatAspectRatio(width: number, height: number): string {
  const shortSide = Math.max(1, Math.min(width, height));
  const longSide = Math.max(width, height);
  const ratio = longSide / shortSide;
  if (Math.abs(ratio - 16 / 9) < 0.04) return '16:9';
  if (Math.abs(ratio - 4 / 3) < 0.04) return '4:3';
  if (Math.abs(ratio - 19.5 / 9) < 0.08) return '19.5:9';
  return `${(ratio * 9).toFixed(1)}:9`;
}

export function isWideFoldableAspect(width: number, height: number): boolean {
  const shortSide = Math.max(1, Math.min(width, height));
  const longSide = Math.max(width, height);
  const ratio = longSide / shortSide;
  return ratio >= 1.30 && ratio <= 1.55;
}

export function rankDevicesForHost(
  hostWidth: number,
  hostHeight: number,
  filter: 'all' | DeviceCategory = 'all'
): RankedDevicePreset[] {
  const hostShort = Math.max(1, Math.min(hostWidth, hostHeight));
  const hostLong = Math.max(hostWidth, hostHeight);
  const hostRatio = hostLong / hostShort;
  const hostIsWideFoldable = isWideFoldableAspect(hostWidth, hostHeight);

  const pool = filter === 'all'
    ? DEVICE_PRESETS.slice()
    : DEVICE_PRESETS.filter((p) => p.category === filter);

  const scored: RankedDevicePreset[] = pool.map((preset): RankedDevicePreset => {
    const devRatio = Math.max(preset.width, preset.height) / Math.max(1, Math.min(preset.width, preset.height));
    let bestRatioDiff = Math.abs(devRatio - hostRatio);
    if (hostIsWideFoldable && preset.displayTag === 'duo' && preset.innerWidth && preset.innerHeight) {
      const innerRatio = Math.max(preset.innerWidth, preset.innerHeight) / Math.max(1, Math.min(preset.innerWidth, preset.innerHeight));
      bestRatioDiff = Math.min(bestRatioDiff, Math.abs(innerRatio - hostRatio));
    }
    // Relative closeness of pixel resolution (short side) as a secondary tie-breaker
    const pxDiff = Math.abs(Math.min(preset.width, preset.height) - hostShort) / hostShort;
    let score = bestRatioDiff + pxDiff * 0.15;
    if (hostIsWideFoldable && preset.displayTag === 'duo') {
      score = Math.max(0, score - 0.15);
    }
    const item: RankedDevicePreset = {
      preset,
      recommended: false,
      ratioDiff: score,
      aspectLabel: formatAspectRatio(preset.width, preset.height)
    };
    return item;
  });

  // Find the top 2 closest matches for the user's phone screen (same category preferred).
  const byMatch = scored.slice().sort((a, b) => {
    if (Math.abs(a.ratioDiff - b.ratioDiff) > 0.005) {
      return a.ratioDiff - b.ratioDiff;
    }
    return b.preset.genOrder - a.preset.genOrder;
  });
  const recModels = new Set<string>();
  for (let i = 0; i < Math.min(2, byMatch.length); i++) {
    if (byMatch[i].ratioDiff <= 0.65) {
      recModels.add(byMatch[i].preset.model);
    }
  }
  for (const item of scored) {
    item.recommended = recModels.has(item.preset.model);
  }

  // Final sort: recommended first (newest first), then iPhone before iPad, then newest -> oldest.
  scored.sort((a, b) => {
    if (a.recommended !== b.recommended) {
      return a.recommended ? -1 : 1;
    }
    if (a.recommended && b.recommended && Math.abs(a.ratioDiff - b.ratioDiff) > 0.01) {
      return a.ratioDiff - b.ratioDiff;
    }
    if (a.preset.category !== b.preset.category) {
      return a.preset.category === 'iphone' ? -1 : 1;
    }
    return b.preset.genOrder - a.preset.genOrder;
  });
  return scored;
}
