import { fileIo as fs } from '@kit.CoreFileKit';
import { DEFAULT_DEVICE_MODEL, findDevicePreset } from './DevicePresets';

export type VmOsType = 'ios' | 'ipados' | 'watch';

export interface VmInstance {
  id: string;
  name: string;
  osType: VmOsType;
  deviceModel: string;
  ipswVersion: string;
  ipswBuild: string;
  rootDir: string; // '' means legacy default <filesDir>/ios-root (base RootFS)
  baseRootKey?: string; // shared read-only lowerdir key, e.g. "ios-27.0-24A437"
  overlayDir?: string; // per-instance writable upperdir, e.g. "vms/<id>/overlay"
  isPrimary: boolean;
  installed: boolean;
  createdAt: number;
}

export interface VmRegistry {
  activeId: string;
  primaryId: string;
  instances: VmInstance[];
}

const REGISTRY_FILENAME = 'vm_instances.json';

function registryPath(filesDir: string): string {
  return `${filesDir}/${REGISTRY_FILENAME}`;
}

export function createDefaultPrimaryVm(deviceModel: string = DEFAULT_DEVICE_MODEL): VmInstance {
  const model = deviceModel && deviceModel.trim().length > 0 ? deviceModel.trim() : DEFAULT_DEVICE_MODEL;
  return {
    id: 'default',
    name: '主模拟器',
    osType: 'ios',
    deviceModel: model,
    ipswVersion: '27.3',
    ipswBuild: '24C69',
    rootDir: '',
    baseRootKey: 'ios-27.3-24C69',
    overlayDir: '',
    isPrimary: true,
    installed: true,
    createdAt: Date.now()
  };
}

export function createDefaultVmRegistry(deviceModel: string = DEFAULT_DEVICE_MODEL): VmRegistry {
  const primary = createDefaultPrimaryVm(deviceModel);
  return {
    activeId: primary.id,
    primaryId: primary.id,
    instances: [primary]
  };
}

function normalizeRegistry(raw: Partial<VmRegistry>, defaultModel: string): VmRegistry {
  const list = Array.isArray(raw.instances) ? raw.instances.slice() : [];
  if (list.length === 0) {
    return createDefaultVmRegistry(defaultModel);
  }
  const hasPrimary = list.some((vm: VmInstance) => vm.isPrimary === true);
  let primaryId = typeof raw.primaryId === 'string' && list.some((v: VmInstance) => v.id === raw.primaryId)
    ? raw.primaryId
    : list[0].id;
  if (!hasPrimary) {
    primaryId = list[0].id;
  }
  const normalized: VmInstance[] = list.map((vm: VmInstance): VmInstance => ({
    id: vm.id,
    name: vm.name,
    osType: vm.osType === 'watch' ? 'watch' : (vm.osType === 'ipados' ? 'ipados' : 'ios'),
    deviceModel: vm.deviceModel || DEFAULT_DEVICE_MODEL,
    ipswVersion: vm.ipswVersion || (vm.osType === 'watch' ? '27.2' : '27.3'),
    ipswBuild: vm.ipswBuild || (vm.osType === 'watch' ? '24S118' : '24C69'),
    rootDir: vm.id === primaryId
      ? ''
      : (typeof vm.rootDir === 'string' && vm.rootDir.length > 0 && vm.rootDir !== 'ios-root'
          ? vm.rootDir
          : `vms/${vm.id}/ios-root`),
    baseRootKey: vm.baseRootKey,
    overlayDir: vm.overlayDir,
    isPrimary: vm.id === primaryId,
    installed: vm.installed === true,
    createdAt: typeof vm.createdAt === 'number' ? vm.createdAt : Date.now()
  }));
  const activeId = typeof raw.activeId === 'string' && normalized.some((v: VmInstance) => v.id === raw.activeId)
    ? raw.activeId
    : primaryId;
  return {
    activeId: activeId,
    primaryId: primaryId,
    instances: normalized
  };
}

export function loadVmRegistry(filesDir: string, defaultModel: string = DEFAULT_DEVICE_MODEL): VmRegistry {
  if (!filesDir) {
    return createDefaultVmRegistry(defaultModel);
  }
  try {
    const path = registryPath(filesDir);
    if (!fs.accessSync(path)) {
      return createDefaultVmRegistry(defaultModel);
    }
    const text = fs.readTextSync(path);
    const parsed = JSON.parse(text) as Partial<VmRegistry>;
    return normalizeRegistry(parsed, defaultModel);
  } catch (_) {
    return createDefaultVmRegistry(defaultModel);
  }
}

export function saveVmRegistry(filesDir: string, registry: VmRegistry): void {
  if (!filesDir) {
    return;
  }
  try {
    if (!fs.accessSync(filesDir)) {
      fs.mkdirSync(filesDir, true);
    }
    const path = registryPath(filesDir);
    const file = fs.openSync(
      path,
      fs.OpenMode.CREATE | fs.OpenMode.TRUNC | fs.OpenMode.WRITE_ONLY
    );
    try {
      fs.writeSync(file.fd, JSON.stringify(registry, null, 2));
    } finally {
      fs.closeSync(file);
    }
  } catch (_) {
    // Best-effort persistence
  }
}

export function getActiveVm(registry: VmRegistry): VmInstance {
  const found = registry.instances.find((vm: VmInstance) => vm.id === registry.activeId);
  if (found) {
    return found;
  }
  return getPrimaryVm(registry);
}

export function getPrimaryVm(registry: VmRegistry): VmInstance {
  const found = registry.instances.find((vm: VmInstance) => vm.id === registry.primaryId || vm.isPrimary);
  return found ?? registry.instances[0];
}

export function syncPrimaryVmVersion(
  registry: VmRegistry,
  osVersion?: string,
  osBuild?: string
): VmRegistry | undefined {
  const ver = (osVersion ?? '').trim();
  const build = (osBuild ?? '').trim();
  if (!ver && !build) {
    return undefined;
  }
  let changed = false;
  const instances = registry.instances.map((vm: VmInstance): VmInstance => {
    if (!(vm.id === registry.primaryId || vm.isPrimary)) {
      return vm;
    }
    const nextVer = ver || vm.ipswVersion;
    const nextBuild = build || vm.ipswBuild;
    const nextKey = nextVer && nextBuild ? `${vm.osType}-${nextVer}-${nextBuild}` : vm.baseRootKey;
    if (nextVer === vm.ipswVersion && nextBuild === vm.ipswBuild && nextKey === vm.baseRootKey) {
      return vm;
    }
    changed = true;
    return {
      id: vm.id,
      name: vm.name,
      osType: vm.osType,
      deviceModel: vm.deviceModel,
      ipswVersion: nextVer,
      ipswBuild: nextBuild,
      rootDir: vm.rootDir,
      baseRootKey: nextKey,
      overlayDir: vm.overlayDir,
      isPrimary: vm.isPrimary,
      installed: vm.installed,
      createdAt: vm.createdAt
    };
  });
  if (!changed) {
    return undefined;
  }
  return {
    activeId: registry.activeId,
    primaryId: registry.primaryId,
    instances: instances
  };
}

export function orderedVmInstances(registry: VmRegistry): VmInstance[] {
  return registry.instances.slice().sort((a: VmInstance, b: VmInstance) => {
    if (a.isPrimary !== b.isPrimary) {
      return a.isPrimary ? -1 : 1;
    }
    return a.createdAt - b.createdAt;
  });
}

export function addVmInstance(
  registry: VmRegistry,
  name: string,
  osType: VmOsType,
  deviceModel: string,
  ipswVersion: string,
  ipswBuild: string
): VmRegistry {
  const slug = `${osType}-${Date.now().toString(36)}`;
  const trimmedName = name.trim().length > 0
    ? name.trim()
    : findDevicePreset(deviceModel).name;
  const baseKey = `${osType}-${ipswVersion}-${ipswBuild}`;
  // Every secondary VM instance gets its own fully isolated rootDir, sysroot,
  // and dedicated 8-byte ioscache/iossystm HSP slots (`hmc_<slot>`, `hms_<slot>`).
  const instance: VmInstance = {
    id: slug,
    name: trimmedName,
    osType: osType,
    deviceModel: deviceModel,
    ipswVersion: ipswVersion,
    ipswBuild: ipswBuild,
    rootDir: `vms/${slug}/ios-root`,
    baseRootKey: baseKey,
    overlayDir: '',
    isPrimary: false,
    installed: false,
    createdAt: Date.now()
  };
  return {
    activeId: instance.id,
    primaryId: registry.primaryId,
    instances: registry.instances.concat([instance])
  };
}

export function setActiveVm(registry: VmRegistry, id: string): VmRegistry {
  if (!registry.instances.some((vm: VmInstance) => vm.id === id)) {
    return registry;
  }
  return {
    activeId: id,
    primaryId: registry.primaryId,
    instances: registry.instances.slice()
  };
}

export function markVmInstalled(
  registry: VmRegistry,
  id: string,
  installed: boolean
): VmRegistry | undefined {
  let changed = false;
  const instances = registry.instances.map((vm: VmInstance): VmInstance => {
    if (vm.id !== id || vm.installed === installed) {
      return vm;
    }
    changed = true;
    return {
      id: vm.id,
      name: vm.name,
      osType: vm.osType,
      deviceModel: vm.deviceModel,
      ipswVersion: vm.ipswVersion,
      ipswBuild: vm.ipswBuild,
      rootDir: vm.rootDir,
      baseRootKey: vm.baseRootKey,
      overlayDir: vm.overlayDir,
      isPrimary: vm.isPrimary,
      installed: installed,
      createdAt: vm.createdAt
    };
  });
  if (!changed) {
    return undefined;
  }
  return {
    activeId: registry.activeId,
    primaryId: registry.primaryId,
    instances: instances
  };
}

export function renameVmInstance(
  registry: VmRegistry,
  id: string,
  newName: string
): VmRegistry | undefined {
  const trimmed = newName.trim();
  if (!trimmed) {
    return undefined;
  }
  let changed = false;
  const instances = registry.instances.map((vm: VmInstance): VmInstance => {
    if (vm.id !== id || vm.name === trimmed) {
      return vm;
    }
    changed = true;
    return {
      id: vm.id,
      name: trimmed,
      osType: vm.osType,
      deviceModel: vm.deviceModel,
      ipswVersion: vm.ipswVersion,
      ipswBuild: vm.ipswBuild,
      rootDir: vm.rootDir,
      baseRootKey: vm.baseRootKey,
      overlayDir: vm.overlayDir,
      isPrimary: vm.isPrimary,
      installed: vm.installed,
      createdAt: vm.createdAt
    };
  });
  if (!changed) {
    return undefined;
  }
  return {
    activeId: registry.activeId,
    primaryId: registry.primaryId,
    instances: instances
  };
}

export function setPrimaryVm(registry: VmRegistry, id: string): VmRegistry {
  if (!registry.instances.some((vm: VmInstance) => vm.id === id)) {
    return registry;
  }
  return {
    activeId: registry.activeId,
    primaryId: id,
    instances: registry.instances.map((vm: VmInstance): VmInstance => ({
      id: vm.id,
      name: vm.name,
      osType: vm.osType,
      deviceModel: vm.deviceModel,
      ipswVersion: vm.ipswVersion,
      ipswBuild: vm.ipswBuild,
      rootDir: vm.rootDir,
      baseRootKey: vm.baseRootKey,
      overlayDir: vm.overlayDir,
      isPrimary: vm.id === id,
      installed: vm.installed,
      createdAt: vm.createdAt
    }))
  };
}

export function updateVmDeviceModel(registry: VmRegistry, id: string, deviceModel: string): VmRegistry {
  if (!registry.instances.some((vm: VmInstance) => vm.id === id)) {
    return registry;
  }
  return {
    activeId: registry.activeId,
    primaryId: registry.primaryId,
    instances: registry.instances.map((vm: VmInstance): VmInstance => ({
      id: vm.id,
      name: vm.name,
      osType: vm.osType,
      deviceModel: vm.id === id ? deviceModel : vm.deviceModel,
      ipswVersion: vm.ipswVersion,
      ipswBuild: vm.ipswBuild,
      rootDir: vm.rootDir,
      baseRootKey: vm.baseRootKey,
      overlayDir: vm.overlayDir,
      isPrimary: vm.isPrimary,
      installed: vm.installed,
      createdAt: vm.createdAt
    }))
  };
}

export function removeVmInstance(registry: VmRegistry, id: string): VmRegistry {
  const target = registry.instances.find((vm: VmInstance) => vm.id === id);
  if (!target || target.isPrimary || registry.instances.length <= 1) {
    return registry;
  }
  const remaining = registry.instances.filter((vm: VmInstance) => vm.id !== id);
  const nextActive = registry.activeId === id ? registry.primaryId : registry.activeId;
  return {
    activeId: nextActive,
    primaryId: registry.primaryId,
    instances: remaining
  };
}

export function vmOsDisplayName(osType: VmOsType): string {
  if (osType === 'watch') return 'watchOS';
  if (osType === 'ipados') return 'iPadOS';
  return 'iOS';
}

export function vmRootLabel(vm: VmInstance): string {
  if (vm.rootDir && vm.rootDir.length > 0 && vm.rootDir !== 'ios-root') {
    return `${vm.rootDir}（独立根与缓存）`;
  }
  return 'ios-root（主实例独立根与缓存）';
}
