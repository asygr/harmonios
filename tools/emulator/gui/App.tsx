import type { GestureResponderEvent, ViewStyle } from "nsh";
import {
  Image,
  Scroll,
  Text,
  View,
  cleanup,
  computed,
  mount,
  signal,
} from "nsh";
import { Dialog, ResizablePanel, ResizablePanelGroup } from "nsh/base";
import { Window, currentWindow, titleBar, type WindowPlacement } from "nsh/desktop";
import { EmulatorNative } from "harmonios-emulator-native";
import { Icon, type IconName } from "./src/icons";
import {
  type AppearanceMode,
  GBadge,
  GButton,
  GInput,
  GMenu,
  GMenuItem,
  GMenuSeparator,
  GProgress,
  GSegmented,
  GSelect,
  GSlider,
  GSwitch,
  GToaster,
  alpha,
  appearance,
  colors,
  finish,
  hovered,
  initGalleryChrome,
  isDark,
  pressSink,
  pressTransition,
  pushToast,
  resizableHandleLook,
  setAppearance,
} from "./src/ui";

type DeviceProfile = "iphone" | "duo" | "watch";
type DuoFoldMode = "folded" | "half" | "unfolded";
type InspectorTab = "none" | "settings" | "logs" | "info";
type InfoSubTab = "info" | "apps" | "profiles";

interface SessionState {
  profile: DeviceProfile;
  duoUnfolded: boolean;
  booting: boolean;
  deviceName: string;
  width: number;
  height: number;
  previewWidth: number;
  previewHeight: number;
  seq: number;
  bytes: number;
  baseUrl: string;
  status: string;
  imagePath: string;
  traps: number;
  tlsTraps: number;
  pacStripped: number;
  elapsedMs: number;
  returned: number | null;
  consoleLines: string[];
  lastEvent: string;
}

interface DeviceRecord {
  id: string;
  udid: string;
  name: string;
  model: string;
  profile: string;
  osVersion: string;
  osName: string;
  duoUnfolded: boolean;
  available: boolean;
  dataDir: string;
  createdAt: number;
}

interface DeviceStoreData {
  selectedId: string;
  devices: DeviceRecord[];
}

interface RuntimeRecord {
  id: string;
  osName: string;
  osVersion: string;
  buildVersion: string;
  productType: string;
  ipswPath: string;
  rootDir: string;
  osMount: string;
  sysosMount: string;
  cachePath: string;
  cacheInfoPath: string;
  ready: boolean;
  installedAt: number;
}

interface InstallState {
  active: boolean;
  phase: string;
  progress: number;
  detail: string;
  error: string;
  runtimeId: string;
}

interface InstalledApp {
  name: string;
  bundleId: string;
  version: string;
  path: string;
  system: boolean;
}

interface OfficialIpswItem {
  id: string;
  deviceId: string;
  deviceName: string;
  category: string;
  osName: string;
  version: string;
  buildId: string;
  url: string;
  filename: string;
  fileSize: number;
  verified: boolean;
  installed: boolean;
  downloadedBytes: number;
}

function parseOfficialIpsws(
  raw: string,
  fallback: OfficialIpswItem[]
): OfficialIpswItem[] {
  try {
    const parsed = JSON.parse(raw);
    return Array.isArray(parsed) ? parsed : fallback;
  } catch {
    return fallback;
  }
}

function formatSizeBytes(bytes: number): string {
  if (!bytes || bytes <= 0) return "Unknown size";
  const gb = bytes / (1024 * 1024 * 1024);
  if (gb >= 1) return `${gb.toFixed(2)} GB`;
  const mb = bytes / (1024 * 1024);
  return `${mb.toFixed(1)} MB`;
}

const DEFAULT_INSTALL_STATE: InstallState = {
  active: false,
  phase: "",
  progress: 0,
  detail: "",
  error: "",
  runtimeId: "",
};

interface DragState {
  startLx: number;
  startLy: number;
  startTs: number;
}

const DEFAULT_STATE: SessionState = {
  profile: "duo",
  duoUnfolded: true,
  booting: false,
  deviceName: "iPhone Duo",
  width: 1744,
  height: 2340,
  previewWidth: 872,
  previewHeight: 1170,
  seq: 0,
  bytes: 0,
  baseUrl: "",
  status: "Idle",
  imagePath: "",
  traps: 0,
  tlsTraps: 0,
  pacStripped: 0,
  elapsedMs: 0,
  returned: null,
  consoleLines: [],
  lastEvent: "",
};

const DEFAULT_STORE: DeviceStoreData = {
  selectedId: "",
  devices: [],
};

const OS_VERSION_ITEMS = [
  { value: "27.3", title: "iOS 27.3" },
  { value: "27.2.1", title: "iOS 27.2.1" },
  { value: "26.6.2", title: "watchOS 26.6.2" },
];

const MODEL_ITEMS = [
  { value: "iPhone 18 Pro", title: "iPhone 18 Pro" },
  { value: "iPhone 16 Pro", title: "iPhone 16 Pro" },
  { value: "iPhone Duo", title: "iPhone Duo" },
  { value: "Apple Watch Series 10", title: "Apple Watch Series 10" },
  { value: "Apple Vision Pro", title: "Apple Vision Pro" },
  { value: "Apple TV 4K", title: "Apple TV 4K" },
];

const APPEARANCE_ITEMS = [
  { value: "system", title: "System" },
  { value: "light", title: "Light" },
  { value: "dark", title: "Dark" },
];

const COLOR_FILTER_ITEMS = [
  { value: "none", title: "None" },
  { value: "grayscale", title: "Grayscale" },
  { value: "protanopia", title: "Red/Green" },
  { value: "deuteranopia", title: "Green/Red" },
  { value: "tritanopia", title: "Blue/Yellow" },
];

const AUDIO_OUTPUT_ITEMS = [
  { value: "system", title: "System" },
  { value: "builtin", title: "Built-in Output" },
  { value: "none", title: "None" },
];

const AUDIO_INPUT_ITEMS = [
  { value: "system", title: "System" },
  { value: "builtin", title: "Built-in Mic" },
  { value: "none", title: "None" },
];

function parseState(raw: string, fallback: SessionState): SessionState {
  try {
    const obj = JSON.parse(raw);
    if (obj && typeof obj === "object" && "status" in obj) {
      return { ...fallback, ...obj };
    }
  } catch {}
  return fallback;
}

function parseStore(raw: string, fallback: DeviceStoreData): DeviceStoreData {
  try {
    const obj = JSON.parse(raw);
    if (obj && Array.isArray(obj.devices)) {
      return obj as DeviceStoreData;
    }
  } catch {}
  return fallback;
}

function parseRuntimes(raw: string, fallback: RuntimeRecord[]): RuntimeRecord[] {
  try {
    const arr = JSON.parse(raw);
    if (Array.isArray(arr)) return arr as RuntimeRecord[];
  } catch {}
  return fallback;
}

function parseInstallState(raw: string, fallback: InstallState): InstallState {
  try {
    const obj = JSON.parse(raw);
    if (obj && typeof obj === "object" && "active" in obj) {
      return { ...fallback, ...obj };
    }
  } catch {}
  return fallback;
}

function parseInstalledApps(raw: string, fallback: InstalledApp[]): InstalledApp[] {
  try {
    const arr = JSON.parse(raw);
    if (Array.isArray(arr)) return arr as InstalledApp[];
  } catch {}
  return fallback;
}

function shortUdid(udid: string): string {
  if (!udid || udid.length <= 22) return udid || "—";
  return `${udid.slice(0, 10)}...${udid.slice(-10)}`;
}

function profileForModel(model: string): DeviceProfile {
  const m = model.toLowerCase();
  if (m.includes("duo") || m.includes("ipad")) return "duo";
  if (m.includes("watch")) return "watch";
  return "iphone";
}

function iconForDevice(dev: DeviceRecord): IconName {
  const m = dev.model.toLowerCase();
  if (dev.profile === "watch" || m.includes("watch")) return "watch";
  if (m.includes("vision")) return "vision";
  if (m.includes("tv")) return "tv";
  if (dev.profile === "duo" || m.includes("duo") || m.includes("ipad")) return "tablet";
  return "mobile";
}

/** Glass floating toolbar pill matching macOS Tahoe / DeviceHub chrome. */
function GlassPill(props: { children: any; style?: ViewStyle }) {
  return (
    <View
      desktop={{ windowDrag: false }}
      style={{
        flexDirection: "row",
        alignItems: "center",
        height: 30,
        paddingHorizontal: 3,
        gap: 2,
        borderRadius: 15,
        borderCurve: "continuous",
        borderWidth: 1,
        borderColor: alpha(colors.border, isDark() ? 0.75 : 0.85),
        backgroundColor: isDark() ? alpha(colors.surface, 0.88) : alpha(colors.surface, 0.94),
        boxShadow: finish.pill.boxShadow,
        ...props.style,
      }}
    >
      {props.children}
    </View>
  );
}

/** Animated Lucide icon button inside a GlassPill with spring pressSink + hover. */
function PillIconButton(props: {
  icon: IconName;
  label: string;
  active?: boolean;
  tone?: "default" | "accent" | "danger" | "success";
  onPress?: () => void;
}) {
  const iconColor = () => {
    if (props.active) return "#ffffff";
    if (props.tone === "danger") return colors.danger;
    if (props.tone === "success") return colors.up;
    return colors.text;
  };
  const bg = () => {
    if (props.active) return "#007aff";
    if (props.tone === "danger") return alpha(colors.danger, 0.14);
    if (props.tone === "success") return alpha(colors.up, 0.16);
    return "transparent";
  };
  return (
    <View
      role="button"
      accessibilityLabel={props.label}
      desktop={{ windowDrag: false }}
      onPress={props.onPress}
      style={{
        width: 26,
        height: 24,
        borderRadius: 12,
        borderCurve: "continuous",
        alignItems: "center",
        justifyContent: "center",
        backgroundColor: bg(),
        ...pressTransition("background-color"),
      }}
      hoverStyle={{
        backgroundColor: props.active ? "#007aff" : alpha(colors.text, 0.08),
      }}
      activeStyle={pressSink(0.9).activeStyle}
    >
      <Icon name={props.icon} size={14} tint={iconColor()} />
    </View>
  );
}

function BootScreen(props: {
  progress: number;
  stageText: string;
  booting: boolean;
  onBoot?: () => void;
}) {
  return (
    <View
      style={{
        flex: 1,
        backgroundColor: "#000000",
        alignItems: "center",
        justifyContent: "center",
        padding: 24,
      }}
    >
      {props.booting ? (
        <View style={{ alignItems: "center", width: 176, gap: 10 }}>
          <GProgress value={props.progress} />
          <Text
            style={{
              fontSize: 11,
              color: "rgba(255,255,255,0.65)",
              textAlign: "center",
            }}
          >
            {props.stageText || "Booting iOS 27.3..."}
          </Text>
        </View>
      ) : (
        <View style={{ alignItems: "center", gap: 14 }}>
          <View
            role="button"
            accessibilityLabel="Boot Simulator"
            onPress={props.onBoot}
            style={{
              width: 76,
              height: 76,
              borderRadius: 38,
              borderCurve: "continuous",
              backgroundColor: "rgba(255,255,255,0.12)",
              borderWidth: 1.5,
              borderColor: "rgba(255,255,255,0.22)",
              alignItems: "center",
              justifyContent: "center",
              ...pressTransition("background-color"),
            }}
            hoverStyle={{
              backgroundColor: "rgba(52,199,89,0.26)",
              borderColor: "rgba(52,199,89,0.65)",
            }}
            activeStyle={pressSink(0.92).activeStyle}
          >
            <Icon name="power" size={32} tint="#ffffff" />
          </View>
          <Text
            style={{
              fontSize: 13,
              fontWeight: "600",
              color: "rgba(255,255,255,0.78)",
            }}
          >
            Boot Simulator
          </Text>
        </View>
      )}
    </View>
  );
}

function InspectorRow(props: {
  icon?: IconName;
  label: string;
  isLast?: boolean;
  children: any;
}) {
  return (
    <View
      style={{
        flexDirection: "row",
        alignItems: "center",
        justifyContent: "space-between",
        paddingHorizontal: 12,
        paddingVertical: 9,
        minHeight: 38,
        borderBottomWidth: props.isLast ? 0 : 1,
        borderBottomColor: colors.line,
        gap: 10,
      }}
    >
      <View style={{ flexDirection: "row", alignItems: "center", gap: 8, flexShrink: 0 }}>
        {props.icon && <Icon name={props.icon} size={14} tint={colors.muted} />}
        <Text style={{ fontSize: 12.5, fontWeight: "500", color: colors.text }}>
          {props.label}
        </Text>
      </View>
      <View
        style={{
          flexDirection: "row",
          alignItems: "center",
          justifyContent: "flex-end",
          flex: 1,
        }}
      >
        {props.children}
      </View>
    </View>
  );
}

function GroupedCard(props: { children: any; style?: ViewStyle }) {
  return (
    <View
      style={{
        borderRadius: 12,
        borderCurve: "continuous",
        borderWidth: 1,
        borderColor: colors.border,
        backgroundColor: colors.surface,
        boxShadow: finish.card.boxShadow,
        overflow: "hidden",
        ...props.style,
      }}
    >
      {props.children}
    </View>
  );
}

export function App() {
  initGalleryChrome();

  const winRef = (() => {
    try {
      return currentWindow();
    } catch {
      return null;
    }
  })();

  const state = signal<SessionState>(
    parseState(EmulatorNative.getState(), DEFAULT_STATE)
  );
  const store = signal<DeviceStoreData>(
    parseStore(EmulatorNative.listDevices(), DEFAULT_STORE)
  );
  const runtimes = signal<RuntimeRecord[]>(
    parseRuntimes(EmulatorNative.listRuntimes(), [])
  );
  const installState = signal<InstallState>(
    parseInstallState(EmulatorNative.getInstallState(), DEFAULT_INSTALL_STATE)
  );
  const installedApps = signal<InstalledApp[]>(
    parseInstalledApps(EmulatorNative.listInstalledApps(), [])
  );
  const officialIpsws = signal<OfficialIpswItem[]>(
    parseOfficialIpsws(EmulatorNative.listOfficialIpsws("all", false), [])
  );
  const runtimeSourceTab = signal<"official" | "local">("official");
  const officialDeviceFilter = signal<"all" | "iphone" | "duo" | "watch">("all");
  const refreshingOfficial = signal(false);
  const showClearAllDialog = signal(false);
  const appSearchQuery = signal("");
  const showRuntimeDialog = signal(false);
  const ipswPathInput = signal("");
  const wasInstalling = signal(false);

  // Layout & Window state
  const sidebarOpen = signal(true);
  const sidebarWidth = signal(256);
  const inspectorWidth = signal(292);
  const compactMode = signal(false);
  const savedPlacement = signal<WindowPlacement | null>(null);
  const inspectorTab = signal<InspectorTab>("none");
  const infoSubTab = signal<InfoSubTab>("info");
  const searchQuery = signal("");
  const availableOnly = signal(false);
  const zoomScale = signal(1.0);
  const landscape = signal(false);
  const duoFoldMode = signal<DuoFoldMode>("unfolded");
  const recording = signal(false);
  const screenBox = signal({ width: 320, height: 640 });
  const drag = signal<DragState | null>(null);

  // Dialog states
  const showCreateDialog = signal(false);
  const newName = signal("iPhone 18 Pro");
  const newOsVersion = signal("27.3");
  const newModel = signal("iPhone 18 Pro");

  const showRenameDialog = signal(false);
  const renameText = signal("");
  const showResetDialog = signal(false);
  const showRemoveDialog = signal(false);

  // Settings panel state
  const liquidGlass = signal(55);
  const colorFilter = signal("none");
  const textSize = signal(35);
  const reduceMotionOpt = signal(false);
  const increaseContrast = signal(false);
  const showBorders = signal(false);
  const reduceTransparency = signal(false);
  const voiceOver = signal(false);
  const slowAnimations = signal(false);
  const soundLevel = signal(15);
  const audioOutput = signal("system");
  const audioInput = signal("system");

  let lastStateRaw = "";
  function refreshState() {
    const raw = EmulatorNative.getState();
    if (raw === lastStateRaw) return;
    lastStateRaw = raw;
    state.set(parseState(raw, state()));
  }

  const isBooting = computed(() => state().booting);

  function refreshRuntimes() {
    runtimes.set(parseRuntimes(EmulatorNative.listRuntimes(), runtimes()));
    store.set(parseStore(EmulatorNative.listDevices(), store()));
  }

  function refreshInstalledApps() {
    installedApps.set(
      parseInstalledApps(EmulatorNative.listInstalledApps(), installedApps())
    );
  }

  function refreshInstallState() {
    const prevActive = wasInstalling();
    const next = parseInstallState(
      EmulatorNative.getInstallState(),
      installState()
    );
    installState.set(next);
    if (next.active) {
      wasInstalling.set(true);
    } else if (prevActive) {
      wasInstalling.set(false);
      refreshRuntimes();
      refreshInstalledApps();
      if (next.error) {
        pushToast({
          title: "IPSW install failed",
          description: next.error,
          tone: "error",
        });
      } else if (next.phase === "Installed") {
        pushToast({
          title: "Runtime installed",
          description: next.detail,
          tone: "success",
        });
      }
    }
  }

  const bootStartedAt = signal<number | null>(null);
  const bootNow = signal(Date.now());

  const pollId = setInterval(() => {
    refreshState();
    const st = state();
    if (st.booting && !st.status.toLowerCase().includes("live")) {
      if (bootStartedAt() === null) bootStartedAt.set(Date.now());
      bootNow.set(Date.now());
    } else if (!st.booting && bootStartedAt() !== null) {
      bootStartedAt.set(null);
    }
    if (showRuntimeDialog() || installState().active || wasInstalling()) {
      refreshInstallState();
    }
  }, 450);
  cleanup(() => clearInterval(pollId));

  const osVersionItems = computed(() => {
    const items: { value: string; title: string }[] = [];
    const seen = new Set<string>();
    for (const rt of runtimes()) {
      if (!seen.has(rt.osVersion)) {
        seen.add(rt.osVersion);
        items.push({
          value: rt.osVersion,
          title: `${rt.osName} ${rt.osVersion} (${rt.buildVersion})${rt.ready ? " · Installed" : ""}`,
        });
      }
    }
    for (const fallback of OS_VERSION_ITEMS) {
      if (!seen.has(fallback.value)) {
        seen.add(fallback.value);
        items.push(fallback);
      }
    }
    return items;
  });

  const filteredApps = computed(() => {
    const q = appSearchQuery().trim().toLowerCase();
    const list = installedApps();
    if (!q) return list;
    return list.filter(
      (a) =>
        a.name.toLowerCase().includes(q) ||
        a.bundleId.toLowerCase().includes(q)
    );
  });

  function refreshOfficialIpsws(refreshNetwork = false) {
    if (refreshNetwork) refreshingOfficial.set(true);
    try {
      const raw = EmulatorNative.listOfficialIpsws(
        officialDeviceFilter(),
        refreshNetwork
      );
      officialIpsws.set(parseOfficialIpsws(raw, officialIpsws()));
      if (refreshNetwork) {
        pushToast({ title: "Updated official IPSW catalog from ipsw.me" });
      }
    } finally {
      if (refreshNetwork) refreshingOfficial.set(false);
    }
  }

  function openRuntimeInstaller() {
    refreshRuntimes();
    refreshInstallState();
    refreshOfficialIpsws(false);
    showRuntimeDialog.set(true);
  }

  function handleDownloadOfficialIpsw(item: OfficialIpswItem) {
    const next = parseInstallState(
      EmulatorNative.downloadAndInstallIpsw(
        item.url,
        item.filename,
        item.fileSize
      ),
      installState()
    );
    installState.set(next);
    if (next.active) {
      wasInstalling.set(true);
      pushToast({
        title: `Downloading ${item.osName} ${item.version} (${item.buildId})`,
        description: "Official Apple CDN · resumable download",
      });
    } else if (next.error) {
      pushToast({
        title: "Cannot start download",
        description: next.error,
        tone: "error",
      });
    }
  }

  function handleCancelInstall() {
    const next = parseInstallState(
      EmulatorNative.cancelInstall(),
      installState()
    );
    installState.set(next);
    wasInstalling.set(false);
    refreshOfficialIpsws(false);
    pushToast({ title: "Download paused" });
  }

  function handleClearAllDataConfirm() {
    const raw = EmulatorNative.clearAllData();
    store.set(parseStore(raw, { selectedId: "", devices: [] }));
    refreshState();
    refreshRuntimes();
    refreshInstalledApps();
    showClearAllDialog.set(false);
    pushToast({
      title: "Cleared all simulator data",
      description: "Start fresh by creating a new simulator.",
    });
  }

  function handlePickIpsw() {
    const picked = EmulatorNative.pickIpswFile().trim();
    if (picked) {
      ipswPathInput.set(picked);
    }
  }

  function handleStartInstallIpsw() {
    const p = ipswPathInput().trim();
    if (!p) {
      pushToast({ title: "Select an .ipsw file first", tone: "info" });
      return;
    }
    const next = parseInstallState(
      EmulatorNative.installIpsw(p),
      installState()
    );
    installState.set(next);
    if (next.active) {
      wasInstalling.set(true);
    } else if (next.error) {
      pushToast({
        title: "Cannot install IPSW",
        description: next.error,
        tone: "error",
      });
    }
  }

  function handleRemoveRuntime(rt: RuntimeRecord) {
    runtimes.set(
      parseRuntimes(EmulatorNative.removeRuntime(rt.id), runtimes())
    );
    store.set(parseStore(EmulatorNative.listDevices(), store()));
    refreshInstalledApps();
    pushToast({
      title: `Removed ${rt.osName} ${rt.osVersion} (${rt.buildVersion})`,
    });
  }

  const selectedDevice = computed<DeviceRecord | null>(() => {
    const s = store();
    return (
      s.devices.find((d) => d.id === s.selectedId) ??
      s.devices.find((d) => d.available) ??
      s.devices[0] ??
      null
    );
  });

  const filteredDevices = computed<DeviceRecord[]>(() => {
    const q = searchQuery().trim().toLowerCase();
    const onlyAvail = availableOnly();
    return store().devices.filter((d) => {
      if (onlyAvail && !d.available) return false;
      if (!q) return true;
      return (
        d.name.toLowerCase().includes(q) ||
        d.model.toLowerCase().includes(q) ||
        d.osVersion.toLowerCase().includes(q)
      );
    });
  });

  const availableDevices = computed(() =>
    filteredDevices().filter((d) => d.available)
  );
  const unavailableDevices = computed(() =>
    filteredDevices().filter((d) => !d.available)
  );

  function toggleCompactMode() {
    const next = !compactMode();
    if (next) {
      try {
        const st = winRef?.state();
        if (st?.placement) savedPlacement.set(st.placement);
        winRef?.setBounds({ size: { width: 376, height: 780 }, animated: true });
      } catch {}
      compactMode.set(true);
    } else {
      compactMode.set(false);
      try {
        const saved = savedPlacement();
        if (saved?.bounds) {
          winRef?.setBounds({ size: saved.bounds.size, animated: true });
        } else {
          winRef?.setBounds({ size: { width: 1120, height: 760 }, animated: true });
        }
      } catch {}
    }
  }

  function handleSelectDevice(dev: DeviceRecord) {
    store.set(parseStore(EmulatorNative.selectDevice(dev.id), store()));
    refreshState();
    refreshInstalledApps();
  }

  function handleBootOrStop() {
    const dev = selectedDevice();
    if (!dev) return;
    if (state().booting) {
      state.set(parseState(EmulatorNative.stopIos(), state()));
      pushToast({ title: `Shut down ${dev.name}` });
    } else {
      store.set(parseStore(EmulatorNative.selectDevice(dev.id), store()));
      state.set(parseState(EmulatorNative.bootIos(), state()));
      pushToast({ title: `Booting ${dev.name}...` });
    }
  }

  function handleRestart() {
    const dev = selectedDevice();
    if (!dev) return;
    state.set(parseState(EmulatorNative.stopIos(), state()));
    setTimeout(() => {
      store.set(parseStore(EmulatorNative.selectDevice(dev.id), store()));
      state.set(parseState(EmulatorNative.bootIos(), state()));
    }, 300);
    pushToast({ title: `Restarting ${dev.name}...` });
  }

  function openCreateWithModel(model: string, osVer = "27.3") {
    newName.set(model);
    newModel.set(model);
    newOsVersion.set(osVer);
    showCreateDialog.set(true);
  }

  function handleCreateSubmit() {
    const model = newModel();
    const name = newName().trim() || model;
    const profile = profileForModel(model);
    const raw = EmulatorNative.createDevice(name, profile, model, newOsVersion());
    store.set(parseStore(raw, store()));
    refreshState();
    showCreateDialog.set(false);
    pushToast({ title: `Created ${name}`, tone: "success" });
  }

  function handleRenameSubmit() {
    const dev = selectedDevice();
    const trimmed = renameText().trim();
    if (!dev || !trimmed) return;
    store.set(parseStore(EmulatorNative.renameDevice(dev.id, trimmed), store()));
    showRenameDialog.set(false);
    pushToast({ title: `Renamed to ${trimmed}` });
  }

  function handleResetConfirm() {
    const dev = selectedDevice();
    if (!dev) return;
    store.set(parseStore(EmulatorNative.resetDevice(dev.id), store()));
    showResetDialog.set(false);
    pushToast({ title: `Reset ${dev.name}`, description: "Content and settings erased." });
  }

  function handleRemoveConfirm() {
    const dev = selectedDevice();
    if (!dev) return;
    store.set(parseStore(EmulatorNative.deleteDevice(dev.id), store()));
    showRemoveDialog.set(false);
    pushToast({ title: `Removed ${dev.name}` });
  }

  function handleShowInFinder() {
    const dev = selectedDevice();
    if (!dev) return;
    EmulatorNative.showInFinder(dev.id);
    pushToast({ title: "Opened in Finder" });
  }

  function handleToggleVisibility() {
    const dev = selectedDevice();
    if (!dev) return;
    store.set(
      parseStore(EmulatorNative.setDeviceAvailable(dev.id, !dev.available), store())
    );
    pushToast({
      title: dev.available
        ? `Moved ${dev.name} to Unavailable`
        : `Moved ${dev.name} to Available`,
    });
  }

  const bezelMetrics = computed(() => {
    const dev = selectedDevice();
    const kind = dev?.profile ?? "iphone";
    let baseW = 290;
    let baseH = 614;
    let radius = 38;

    if (kind === "duo") {
      const fm = duoFoldMode();
      if (fm === "folded") {
        baseW = 278;
        baseH = 580;
        radius = 40;
      } else if (fm === "half") {
        baseW = 458;
        baseH = 418;
        radius = 34;
      } else {
        baseW = 536;
        baseH = 398;
        radius = 36;
      }
    } else if (kind === "watch") {
      baseW = 216;
      baseH = 262;
      radius = 50;
    }

    if (landscape()) {
      const tmp = baseW;
      baseW = baseH;
      baseH = tmp;
    }

    const z = zoomScale();
    return {
      width: Math.round(baseW * z),
      height: Math.round(baseH * z),
      radius: Math.round(radius * z),
      kind,
    };
  });

  const bootProgress = computed(() => {
    const st = state();
    if (!st.booting) return 0;
    if (st.status.toLowerCase().includes("live") && st.seq > 0 && st.bytes > 0) {
      return 1;
    }
    const started = bootStartedAt();
    const sec = started ? Math.max(0.5, (bootNow() - started) / 1000) : 0.5;
    return Math.min(0.92, 0.06 + (1 - Math.exp(-sec / 55)) * 0.86);
  });

  function mapToDevicePoint(lx: number, ly: number) {
    const box = screenBox();
    const st = state();
    const nx = Math.max(0, Math.min(1, lx / Math.max(1, box.width)));
    const ny = Math.max(0, Math.min(1, ly / Math.max(1, box.height)));
    return {
      devX: Math.round(nx * st.width),
      devY: Math.round(ny * st.height),
    };
  }

  function handleResponderGrant(e: GestureResponderEvent) {
    const lx = (e as any)?.nativeEvent?.locationX ?? 0;
    const ly = (e as any)?.nativeEvent?.locationY ?? 0;
    drag.set({ startLx: lx, startLy: ly, startTs: Date.now() });
  }

  function handleResponderRelease(e: GestureResponderEvent) {
    const d = drag();
    drag.set(null);
    if (!d || !state().booting) return;
    const lx = (e as any)?.nativeEvent?.locationX ?? d.startLx;
    const ly = (e as any)?.nativeEvent?.locationY ?? d.startLy;
    const dist = Math.hypot(lx - d.startLx, ly - d.startLy);
    const dt = Date.now() - d.startTs;
    const p1 = mapToDevicePoint(d.startLx, d.startLy);
    const p2 = mapToDevicePoint(lx, ly);
    if (dist > 14) {
      state.set(
        parseState(
          EmulatorNative.sendSwipe(
            p1.devX,
            p1.devY,
            p2.devX,
            p2.devY,
            Math.max(120, Math.min(600, dt))
          ),
          state()
        )
      );
    } else if (dt > 500) {
      state.set(
        parseState(EmulatorNative.sendLongPress(p2.devX, p2.devY), state())
      );
    } else {
      state.set(parseState(EmulatorNative.sendTap(p2.devX, p2.devY), state()));
    }
  }

  const trafficLeft = () => Math.max(76, titleBar().left + 10);
  const titleBarH = () => Math.max(42, titleBar().height || 42);

  function renderDeviceRow(dev: DeviceRecord, dimmed: boolean) {
    const isSel = selectedDevice()?.id === dev.id;
    return (
      <View
        role="button"
        onPress={() => handleSelectDevice(dev)}
        style={{
          flexDirection: "row",
          alignItems: "center",
          paddingHorizontal: 10,
          paddingVertical: 8,
          borderRadius: 10,
          borderCurve: "continuous",
          marginBottom: 2,
          backgroundColor: isSel
            ? isDark()
              ? colors.sidebarSelected
              : "#007aff"
            : "transparent",
          opacity: dimmed && !isSel ? 0.58 : 1,
          gap: 10,
          ...pressTransition("background-color"),
        }}
        hoverStyle={isSel ? undefined : hovered()}
        activeStyle={pressSink(0.985).activeStyle}
      >
        <View
          style={{
            width: 30,
            height: 30,
            borderRadius: 15,
            backgroundColor: isSel
              ? isDark()
                ? alpha("#0a84ff", 0.3)
                : "rgba(255,255,255,0.22)"
              : alpha(colors.text, 0.08),
            alignItems: "center",
            justifyContent: "center",
          }}
        >
          <Icon
            name={iconForDevice(dev)}
            size={15}
            tint={isSel ? "#ffffff" : colors.muted}
          />
        </View>
        <View style={{ flex: 1 }}>
          <Text
            style={{
              fontSize: 13,
              fontWeight: "600",
              color: isSel ? "#ffffff" : colors.text,
            }}
          >
            {dev.name}
          </Text>
          <Text
            style={{
              fontSize: 11,
              color: isSel ? "rgba(255,255,255,0.8)" : colors.muted,
              marginTop: 1,
            }}
          >
            {dev.model}
          </Text>
        </View>
        <Text
          style={{
            fontSize: 12,
            color: isSel ? "rgba(255,255,255,0.85)" : colors.muted,
          }}
        >
          {dev.osVersion}
        </Text>
      </View>
    );
  }

  return (
    <View
      style={{
        flex: 1,
        backgroundColor: colors.background,
      }}
    >
      <ResizablePanelGroup
        axis="horizontal"
        class="flex-1"
        {...resizableHandleLook("horizontal")}
      >
        {/* LEFT SIDEBAR (nsh/base ResizablePanel, SafeArea aware for macOS traffic lights!) */}
        <ResizablePanel
          size={sidebarWidth()}
          minSize={200}
          maxSize={340}
          fixed={true}
          visible={!compactMode() && sidebarOpen()}
          onResize={(ev) => sidebarWidth.set(ev.size)}
        >
          <View
            style={{
              flex: 1,
              backgroundColor: colors.sidebar,
            }}
          >
            {/* Unified macOS Titlebar Row aligned with Traffic Lights */}
            <View
              desktop={{ windowDrag: true }}
              style={{
                height: titleBarH(),
                paddingLeft: trafficLeft(),
                paddingRight: 10,
                flexDirection: "row",
                alignItems: "center",
                justifyContent: "flex-end",
                gap: 6,
              }}
            >
              <GlassPill>
                <GMenu
                  trigger={
                    <PillIconButton icon="plus" label="New Simulator" />
                  }
                >
                  <View style={{ paddingHorizontal: 10, paddingVertical: 4 }}>
                    <Text
                      style={{
                        fontSize: 11,
                        fontWeight: "600",
                        color: colors.muted,
                      }}
                    >
                      Simulators
                    </Text>
                  </View>
                  <GMenuItem
                    label="iPhone..."
                    icon="mobile"
                    onSelect={() => openCreateWithModel("iPhone 18 Pro", "27.3")}
                  />
                  <GMenuItem
                    label="iPhone Duo..."
                    icon="tablet"
                    onSelect={() => openCreateWithModel("iPhone Duo", "27.3")}
                  />
                  <GMenuItem
                    label="Apple Watch..."
                    icon="watch"
                    onSelect={() =>
                      openCreateWithModel("Apple Watch Series 10", "27.3")
                    }
                  />
                  <GMenuItem
                    label="Apple Vision Pro..."
                    icon="vision"
                    onSelect={() =>
                      openCreateWithModel("Apple Vision Pro", "27.3")
                    }
                  />
                  <GMenuItem
                    label="Apple TV..."
                    icon="tv"
                    onSelect={() => openCreateWithModel("Apple TV 4K", "27.3")}
                  />
                  <GMenuSeparator />
                  <GMenuItem
                    label="Download / Install IPSW..."
                    icon="download"
                    onSelect={openRuntimeInstaller}
                  />
                  <GMenuItem
                    label="Clear All Simulators..."
                    icon="trash"
                    destructive
                    onSelect={() => showClearAllDialog.set(true)}
                  />
                  <GMenuItem
                    label="Pair Nearby Device..."
                    icon="wifi"
                    onSelect={() =>
                      pushToast({ title: "Searching for nearby devices..." })
                    }
                  />
                </GMenu>

                <PillIconButton
                  icon="filter"
                  label="Filter Available"
                  active={availableOnly()}
                  onPress={() => availableOnly.set(!availableOnly())}
                />
              </GlassPill>

              <GlassPill>
                <PillIconButton
                  icon="sidebar"
                  label="Hide Sidebar"
                  onPress={() => sidebarOpen.set(false)}
                />
              </GlassPill>
            </View>

            {/* Search Input (nsh/base GInput) */}
            <View
              style={{
                paddingHorizontal: 12,
                paddingTop: 4,
                paddingBottom: 10,
                flexDirection: "row",
                alignItems: "center",
                gap: 6,
              }}
            >
              <Icon name="search" size={13} tint={colors.muted} />
              <View style={{ flex: 1 }}>
                <GInput
                  value={searchQuery()}
                  placeholder="Search"
                  onChange={(v) => searchQuery.set(v)}
                />
              </View>
            </View>

            {/* Persistent Device List */}
            <Scroll style={{ flex: 1, paddingHorizontal: 10 }}>
              <Text
                style={{
                  fontSize: 11,
                  fontWeight: "600",
                  color: colors.muted,
                  marginBottom: 6,
                  paddingHorizontal: 6,
                }}
              >
                Available
              </Text>
              {() => availableDevices().map((d) => renderDeviceRow(d, false))}

              <Text
                style={{
                  fontSize: 11,
                  fontWeight: "600",
                  color: colors.muted,
                  marginTop: 14,
                  marginBottom: 6,
                  paddingHorizontal: 6,
                }}
              >
                Unavailable
              </Text>
              {() =>
                unavailableDevices().length === 0 ? (
                  <Text
                    style={{
                      fontSize: 12,
                      color: colors.faint,
                      paddingHorizontal: 8,
                    }}
                  >
                    None
                  </Text>
                ) : (
                  unavailableDevices().map((d) => renderDeviceRow(d, true))
                )
              }
            </Scroll>
          </View>
        </ResizablePanel>

        {/* CENTER STAGE (nsh/base ResizablePanel) */}
        <ResizablePanel minSize={300}>
          <View
            style={{
              flex: 1,
              backgroundColor: isDark() ? colors.background : "#ffffff",
              flexDirection: "column",
            }}
          >
        {/* Top Unified Titlebar (SafeArea aware when sidebar is collapsed or compactMode!) */}
        {() => {
          const booting = isBooting();
          const dev = selectedDevice();
          const needTrafficPad = compactMode() || !sidebarOpen();
          return (
            <View
              desktop={{ windowDrag: true }}
              style={{
                height: titleBarH(),
                paddingLeft: needTrafficPad ? trafficLeft() : 16,
                paddingRight: 14,
                flexDirection: "row",
                alignItems: "center",
                justifyContent: "space-between",
                gap: 8,
              }}
            >
              {/* Left: Reopen Sidebar + Device Title */}
              <View
                style={{ flexDirection: "row", alignItems: "center", gap: 10 }}
              >
                {!compactMode() && !sidebarOpen() && (
                  <GlassPill>
                    <PillIconButton
                      icon="sidebar"
                      label="Show Sidebar"
                      onPress={() => sidebarOpen.set(true)}
                    />
                  </GlassPill>
                )}
                {dev ? (
                  <View>
                    <Text
                      style={{
                        fontSize: 13.5,
                        fontWeight: "700",
                        color: colors.text,
                      }}
                    >
                      {dev.name}
                    </Text>
                    <Text style={{ fontSize: 11, color: colors.muted }}>
                      {`${dev.osName} ${dev.osVersion}${booting ? " · Running" : ""}`}
                    </Text>
                  </View>
                ) : (
                  <Text
                    style={{
                      fontSize: 13.5,
                      fontWeight: "700",
                      color: colors.text,
                    }}
                  >
                    Harmonios Emulator
                  </Text>
                )}
              </View>

              {/* Right: Apple Simulator / DeviceHub Glass Toolbar Pills (only when a simulator exists) */}
              {dev && (
                <View
                  style={{ flexDirection: "row", alignItems: "center", gap: 8 }}
                >
                  {!compactMode() && (
                    <>
                      <GlassPill>
                        <PillIconButton
                          icon="keyboard"
                          label="Hardware Keyboard"
                          onPress={() =>
                            pushToast({ title: "Hardware keyboard connected" })
                          }
                        />
                        <PillIconButton
                          icon="app-switcher"
                          label="App Switcher"
                          onPress={() => {
                            EmulatorNative.sendKey("APP_SWITCH");
                            pushToast({ title: "App Switcher" });
                          }}
                        />
                      </GlassPill>

                      <GlassPill>
                        <PillIconButton
                          icon="zoom-out"
                          label="Zoom Out"
                          onPress={() =>
                            zoomScale.set(
                              Math.max(0.55, +(zoomScale() - 0.1).toFixed(2))
                            )
                          }
                        />
                        <PillIconButton
                          icon="zoom-in"
                          label="Zoom In"
                          onPress={() =>
                            zoomScale.set(
                              Math.min(1.45, +(zoomScale() + 0.1).toFixed(2))
                            )
                          }
                        />
                      </GlassPill>

                      <GlassPill>
                        <PillIconButton
                          icon={booting ? "stop" : "play"}
                          label={booting ? "Shut Down" : "Boot Simulator"}
                          tone={booting ? "danger" : "success"}
                          onPress={handleBootOrStop}
                        />
                      </GlassPill>
                    </>
                  )}

                  <GlassPill>
                    <PillIconButton
                      icon={compactMode() ? "maximize" : "minimize"}
                      label={compactMode() ? "Expand Hub" : "Compact Mode"}
                      active={compactMode()}
                      onPress={toggleCompactMode}
                    />
                    <GMenu
                      trigger={
                        <PillIconButton icon="more" label="More Actions" />
                      }
                    >
                      <GMenuItem
                        label={booting ? "Shut Down" : "Boot"}
                        icon="power"
                        onSelect={handleBootOrStop}
                      />
                      <GMenuSeparator />
                      <GMenuItem
                        label="Restart"
                        icon="rotate-ccw"
                        onSelect={handleRestart}
                      />
                      <GMenuSeparator />
                      <GMenuItem
                        label="Show in Finder"
                        icon="folder"
                        onSelect={handleShowInFinder}
                      />
                      <GMenuItem
                        label="Rename..."
                        icon="pencil"
                        onSelect={() => {
                          renameText.set(dev.name);
                          showRenameDialog.set(true);
                        }}
                      />
                      <GMenuSeparator />
                      <GMenuItem
                        label="CarPlay Simulator (Unavailable)"
                        icon="car"
                        onSelect={() =>
                          pushToast({ title: "CarPlay Simulator is not available yet" })
                        }
                      />
                      <GMenuSeparator />
                      <GMenuItem
                        label="Reset Content and Settings..."
                        icon="refresh"
                        onSelect={() => showResetDialog.set(true)}
                      />
                      <GMenuItem
                        label="Pair Apple Watch..."
                        icon="watch"
                        onSelect={() =>
                          openCreateWithModel("Apple Watch Series 10", "27.3")
                        }
                      />
                      <GMenuSeparator />
                      <GMenuItem
                        label="Remove..."
                        icon="trash"
                        destructive
                        onSelect={() => showRemoveDialog.set(true)}
                      />
                    </GMenu>
                  </GlassPill>

                  {!compactMode() && (
                    <GlassPill>
                      <PillIconButton
                        icon="sliders"
                        label="Settings"
                        active={inspectorTab() === "settings"}
                        onPress={() =>
                          inspectorTab.set(
                            inspectorTab() === "settings" ? "none" : "settings"
                          )
                        }
                      />
                      <PillIconButton
                        icon="file-text"
                        label="Console Logs"
                        active={inspectorTab() === "logs"}
                        onPress={() =>
                          inspectorTab.set(
                            inspectorTab() === "logs" ? "none" : "logs"
                          )
                        }
                      />
                      <PillIconButton
                        icon="info"
                        label="Device Info"
                        active={inspectorTab() === "info"}
                        onPress={() =>
                          inspectorTab.set(
                            inspectorTab() === "info" ? "none" : "info"
                          )
                        }
                      />
                    </GlassPill>
                  )}
                </View>
              )}
            </View>
          );
        }}

        {/* Device Bezel Stage */}
        {() => {
          const st = state();
          const dev = selectedDevice();
          if (!dev) {
            const readyRt = runtimes().find((r) => r.ready);
            return (
              <View
                style={{
                  flex: 1,
                  alignItems: "center",
                  justifyContent: "center",
                  padding: 32,
                  gap: 14,
                }}
              >
                <View
                  style={{
                    width: 60,
                    height: 60,
                    borderRadius: 16,
                    borderCurve: "continuous",
                    backgroundColor: alpha(colors.accent, 0.12),
                    alignItems: "center",
                    justifyContent: "center",
                  }}
                >
                  <Icon name="mobile" size={28} tint={colors.accent} />
                </View>
                <View style={{ alignItems: "center", gap: 6, maxWidth: 380 }}>
                  <Text
                    style={{
                      fontSize: 16,
                      fontWeight: "600",
                      color: colors.text,
                    }}
                  >
                    No Simulators Yet
                  </Text>
                  <Text
                    style={{
                      fontSize: 12.5,
                      color: colors.muted,
                      textAlign: "center",
                    }}
                  >
                    {readyRt
                      ? `${readyRt.osName} ${readyRt.osVersion} (${readyRt.buildVersion}) runtime is ready. Create an iPhone simulator to boot it.`
                      : "Download an official Apple IPSW firmware or install a local .ipsw, then create your first iPhone simulator."}
                  </Text>
                </View>
                <View
                  style={{
                    flexDirection: "row",
                    alignItems: "center",
                    gap: 10,
                    marginTop: 4,
                  }}
                >
                  <GButton
                    label="Create iPhone Simulator"
                    icon="plus"
                    variant="primary"
                    onPress={() =>
                      openCreateWithModel(
                        "iPhone 18 Pro",
                        readyRt?.osVersion ?? "27.3"
                      )
                    }
                  />
                  <GButton
                    label="Download Official IPSW..."
                    icon="download"
                    onPress={openRuntimeInstaller}
                  />
                </View>
              </View>
            );
          }

          const metrics = bezelMetrics();
          const hasLiveFrame =
            st.booting && st.seq > 0 && st.bytes > 0 && st.baseUrl.length > 0 && st.status.toLowerCase().includes("live");
          const liveUrl = hasLiveFrame
            ? `${st.baseUrl}/frame.bmp?seq=${st.seq}`
            : "";

          const btnColor = isDark() ? "#4d5060" : "#38383d";
          const isLandscape = landscape();
          const isDuoUnfolded =
            metrics.kind === "duo" && duoFoldMode() !== "folded";
          const isIphonePortrait =
            (metrics.kind === "iphone" ||
              (metrics.kind === "duo" && duoFoldMode() === "folded")) &&
            !isLandscape;
          const isIphoneLandscape =
            (metrics.kind === "iphone" ||
              (metrics.kind === "duo" && duoFoldMode() === "folded")) &&
            isLandscape;
          const isWatch = metrics.kind === "watch";

          const watchBandWidth = Math.round(metrics.width * 0.56);
          const watchBandHeight = Math.round(metrics.height * 0.24);

          return (
            <View
              style={{
                flex: 1,
                alignItems: "center",
                justifyContent: "center",
                padding: 14,
              }}
            >
              <View style={{ alignItems: "center" }}>
                {/* Top edge: Apple Watch top band OR iPhone landscape buttons OR iPhone Duo top-right button */}
                {isWatch && (
                  <View
                    style={{
                      width: watchBandWidth,
                      height: watchBandHeight,
                      marginBottom: -10,
                      borderTopLeftRadius: 16,
                      borderTopRightRadius: 16,
                      borderCurve: "continuous",
                      backgroundColor: isDark() ? "#2a2d36" : "#d4d5dc",
                      borderWidth: 1,
                      borderBottomWidth: 0,
                      borderColor: isDark() ? "#3d414e" : "#c0c2cc",
                    }}
                  />
                )}

                {isIphoneLandscape && (
                  <View
                    style={{
                      width: metrics.width,
                      flexDirection: "row",
                      justifyContent: "flex-start",
                      paddingLeft: Math.round(metrics.width * 0.17),
                      gap: 8,
                      marginBottom: -1,
                    }}
                  >
                    <View
                      style={{
                        width: 18,
                        height: 3,
                        borderRadius: 2,
                        backgroundColor: btnColor,
                        marginRight: 6,
                      }}
                    />
                    <View
                      style={{
                        width: 36,
                        height: 3,
                        borderRadius: 2,
                        backgroundColor: btnColor,
                      }}
                    />
                    <View
                      style={{
                        width: 36,
                        height: 3,
                        borderRadius: 2,
                        backgroundColor: btnColor,
                      }}
                    />
                  </View>
                )}

                {isDuoUnfolded && (
                  <View
                    style={{
                      width: metrics.width,
                      flexDirection: "row",
                      justifyContent: "flex-end",
                      paddingRight: Math.round(metrics.width * 0.14),
                      gap: 10,
                      marginBottom: -1,
                    }}
                  >
                    <View
                      style={{
                        width: 44,
                        height: 3,
                        borderRadius: 2,
                        backgroundColor: btnColor,
                      }}
                    />
                  </View>
                )}

                {/* Middle row: Left buttons + Device Shell + Right buttons */}
                <View style={{ flexDirection: "row", alignItems: "flex-start" }}>
                  {/* Left edge: iPhone portrait Action + Volume Up/Down in upper third */}
                  {isIphonePortrait && (
                    <View
                      style={{
                        marginRight: -1,
                        marginTop: Math.round(metrics.height * 0.17),
                        gap: 8,
                        alignItems: "flex-end",
                      }}
                    >
                      <View
                        role="button"
                        accessibilityLabel="Action Button"
                        onPress={() => pushToast({ title: "Action Button" })}
                        style={{
                          width: 3,
                          height: 18,
                          borderRadius: 2,
                          backgroundColor: btnColor,
                          marginBottom: 8,
                        }}
                      />
                      <View
                        role="button"
                        accessibilityLabel="Volume Up"
                        onPress={() => EmulatorNative.sendKey("VOLUME_UP")}
                        style={{
                          width: 3,
                          height: 36,
                          borderRadius: 2,
                          backgroundColor: btnColor,
                        }}
                      />
                      <View
                        role="button"
                        accessibilityLabel="Volume Down"
                        onPress={() => EmulatorNative.sendKey("VOLUME_DOWN")}
                        style={{
                          width: 3,
                          height: 36,
                          borderRadius: 2,
                          backgroundColor: btnColor,
                        }}
                      />
                    </View>
                  )}

                  {/* Outer Hardware Shell */}
                  <View
                    style={{
                      width: metrics.width,
                      height: metrics.height,
                      borderRadius: metrics.radius,
                      borderCurve: "continuous",
                      backgroundColor: "#000000",
                      borderWidth: isWatch ? 9 : 6,
                      borderColor: isWatch
                        ? isDark()
                          ? "#4b4f5e"
                          : "#32343b"
                        : isDark()
                        ? "#383b48"
                        : "#222226",
                      boxShadow: isDark()
                        ? "0 20px 50px rgba(0,0,0,0.55)"
                        : "0 18px 44px rgba(0,0,0,0.18)",
                      overflow: "hidden",
                    }}
                  >
                    <View
                      onStartShouldSetResponder={() => st.booting && hasLiveFrame}
                      onResponderGrant={handleResponderGrant}
                      onResponderRelease={handleResponderRelease}
                      onLayout={(e: any) => {
                        const layout = e?.nativeEvent?.layout ?? e;
                        if (layout?.width && layout?.height) {
                          screenBox.set({
                            width: layout.width,
                            height: layout.height,
                          });
                        }
                      }}
                      style={{ flex: 1, backgroundColor: "#000000" }}
                    >
                      {hasLiveFrame ? (
                        <Image
                          src={liveUrl}
                          fadeDuration={0}
                          style={{ width: "100%", height: "100%" }}
                        />
                      ) : (
                        <BootScreen
                          progress={bootProgress()}
                          stageText={st.status}
                          booting={st.booting}
                          onBoot={handleBootOrStop}
                        />
                      )}
                    </View>
                  </View>

                  {/* Right edge: iPhone portrait Power button (upper-third, aligned opposite Volume) */}
                  {isIphonePortrait && (
                    <View
                      style={{
                        marginLeft: -1,
                        marginTop: Math.round(metrics.height * 0.24),
                      }}
                    >
                      <View
                        role="button"
                        accessibilityLabel="Side Button"
                        onPress={() => EmulatorNative.sendKey("POWER")}
                        style={{
                          width: 3,
                          height: 58,
                          borderRadius: 2,
                          backgroundColor: btnColor,
                        }}
                      />
                    </View>
                  )}

                  {/* Right edge: iPhone Duo unfolded side rocker + power button */}
                  {isDuoUnfolded && (
                    <View
                      style={{
                        marginLeft: -1,
                        marginTop: Math.round(metrics.height * 0.26),
                        gap: 14,
                      }}
                    >
                      <View
                        role="button"
                        accessibilityLabel="Side Button"
                        onPress={() => EmulatorNative.sendKey("POWER")}
                        style={{
                          width: 3,
                          height: 40,
                          borderRadius: 2,
                          backgroundColor: btnColor,
                        }}
                      />
                      <View
                        role="button"
                        accessibilityLabel="Volume Rocker"
                        onPress={() => EmulatorNative.sendKey("VOLUME_UP")}
                        style={{
                          width: 3,
                          height: 62,
                          borderRadius: 2,
                          backgroundColor: btnColor,
                        }}
                      />
                    </View>
                  )}

                  {/* Right edge: Apple Watch Digital Crown + Side Button */}
                  {isWatch && (
                    <View
                      style={{
                        marginLeft: -2,
                        marginTop: Math.round(metrics.height * 0.21),
                        gap: 16,
                      }}
                    >
                      <View
                        role="button"
                        accessibilityLabel="Digital Crown"
                        onPress={() => {
                          EmulatorNative.sendKey("HOME");
                          pushToast({ title: "Digital Crown" });
                        }}
                        style={{
                          width: 8,
                          height: 36,
                          borderTopRightRadius: 4,
                          borderBottomRightRadius: 4,
                          borderCurve: "continuous",
                          backgroundColor: isDark() ? "#636878" : "#454852",
                          borderWidth: 1,
                          borderLeftWidth: 0,
                          borderColor: isDark() ? "#7a8094" : "#2b2d33",
                        }}
                      />
                      <View
                        role="button"
                        accessibilityLabel="Side Button"
                        onPress={() => {
                          EmulatorNative.sendKey("APP_SWITCH");
                          pushToast({ title: "Side Button" });
                        }}
                        style={{
                          width: 4,
                          height: 46,
                          borderTopRightRadius: 3,
                          borderBottomRightRadius: 3,
                          backgroundColor: isDark() ? "#545866" : "#3a3c44",
                        }}
                      />
                    </View>
                  )}
                </View>

                {/* Bottom edge: Apple Watch bottom band OR iPhone landscape Power button */}
                {isWatch && (
                  <View
                    style={{
                      width: watchBandWidth,
                      height: watchBandHeight,
                      marginTop: -10,
                      borderBottomLeftRadius: 16,
                      borderBottomRightRadius: 16,
                      borderCurve: "continuous",
                      backgroundColor: isDark() ? "#2a2d36" : "#d4d5dc",
                      borderWidth: 1,
                      borderTopWidth: 0,
                      borderColor: isDark() ? "#3d414e" : "#c0c2cc",
                    }}
                  />
                )}

                {isIphoneLandscape && (
                  <View
                    style={{
                      width: metrics.width,
                      flexDirection: "row",
                      justifyContent: "flex-start",
                      paddingLeft: Math.round(metrics.width * 0.24),
                      marginTop: -1,
                    }}
                  >
                    <View
                      style={{
                        width: 58,
                        height: 3,
                        borderRadius: 2,
                        backgroundColor: btnColor,
                      }}
                    />
                  </View>
                )}
              </View>
            </View>
          );
        }}

        {/* Bottom Floating Control Pills */}
        {() => {
          const dev = selectedDevice();
          if (!dev) return null;
          return (
            <View
              style={{
                height: 52,
                flexDirection: "row",
                alignItems: "center",
                justifyContent: "center",
                gap: 10,
                paddingBottom: 10,
              }}
            >
              <GlassPill>
                <PillIconButton
                  icon="apps"
                  label="Home"
                  onPress={() => {
                    EmulatorNative.sendKey("HOME");
                    pushToast({ title: "Home" });
                  }}
                />
                <PillIconButton
                  icon="camera"
                  label="Screenshot"
                  onPress={() => pushToast({ title: "Screenshot saved" })}
                />
                <PillIconButton
                  icon="record"
                  label="Record Screen"
                  active={recording()}
                  tone={recording() ? "danger" : "default"}
                  onPress={() => {
                    recording.set(!recording());
                    pushToast({
                      title: recording()
                        ? "Recording screen..."
                        : "Recording stopped",
                    });
                  }}
                />
              </GlassPill>

              <GlassPill>
                <PillIconButton
                  icon="rotate-cw"
                  label="Rotate"
                  active={landscape()}
                  onPress={() => landscape.set(!landscape())}
                />
                {dev?.profile === "duo" && (
                  <>
                    <PillIconButton
                      icon="mobile"
                      label="Folded"
                      active={duoFoldMode() === "folded"}
                      onPress={() => {
                        duoFoldMode.set("folded");
                        EmulatorNative.setDuoUnfolded(false);
                      }}
                    />
                    <PillIconButton
                      icon="book"
                      label="Half-Folded"
                      active={duoFoldMode() === "half"}
                      onPress={() => {
                        duoFoldMode.set("half");
                        EmulatorNative.setDuoUnfolded(true);
                      }}
                    />
                    <PillIconButton
                      icon="rect"
                      label="Unfolded"
                      active={duoFoldMode() === "unfolded"}
                      onPress={() => {
                        duoFoldMode.set("unfolded");
                        EmulatorNative.setDuoUnfolded(true);
                      }}
                    />
                  </>
                )}
              </GlassPill>
            </View>
          );
        }}
          </View>
        </ResizablePanel>

        {/* RIGHT INSPECTOR PANEL (nsh/base ResizablePanel: Settings / Logs / Info) */}
        <ResizablePanel
          size={inspectorWidth()}
          minSize={248}
          maxSize={380}
          fixed={true}
          visible={!compactMode() && Boolean(selectedDevice()) && inspectorTab() !== "none"}
          onResize={(ev) => inspectorWidth.set(ev.size)}
        >
          {() => {
            const tab = inspectorTab();
            const dev = selectedDevice();
            const st = state();

            return (
              <View
                style={{
                  flex: 1,
                  backgroundColor: colors.sidebar,
                  paddingTop: 12,
                  paddingHorizontal: 12,
                  paddingBottom: 12,
                }}
              >
            {tab === "settings" && (
              <Scroll style={{ flex: 1 }}>
                <GroupedCard style={{ marginBottom: 14 }}>
                  <InspectorRow icon="sun-moon" label="Appearance">
                    <GSelect
                      value={appearance()}
                      items={APPEARANCE_ITEMS}
                      onChange={(v) => setAppearance(v as AppearanceMode)}
                    />
                  </InspectorRow>

                  <InspectorRow icon="layers" label="Liquid Glass">
                    <View style={{ width: 112 }}>
                      <GSlider
                        min={0}
                        max={100}
                        value={liquidGlass()}
                        onChange={(v) => liquidGlass.set(v)}
                      />
                    </View>
                  </InspectorRow>

                  <InspectorRow icon="palette" label="Color Filter">
                    <GSelect
                      value={colorFilter()}
                      items={COLOR_FILTER_ITEMS}
                      onChange={(v) => {
                        if (v) colorFilter.set(v);
                      }}
                    />
                  </InspectorRow>

                  <InspectorRow icon="type" label="Text Size">
                    <View style={{ width: 112 }}>
                      <GSlider
                        min={0}
                        max={100}
                        value={textSize()}
                        onChange={(v) => textSize.set(v)}
                      />
                    </View>
                  </InspectorRow>

                  <InspectorRow icon="spark" label="Reduce Motion">
                    <GSwitch
                      checked={reduceMotionOpt()}
                      onChange={(v) => reduceMotionOpt.set(v)}
                    />
                  </InspectorRow>

                  <InspectorRow icon="contrast" label="Increase Contrast">
                    <GSwitch
                      checked={increaseContrast()}
                      onChange={(v) => increaseContrast.set(v)}
                    />
                  </InspectorRow>

                  <InspectorRow icon="columns" label="Show Borders">
                    <GSwitch
                      checked={showBorders()}
                      onChange={(v) => showBorders.set(v)}
                    />
                  </InspectorRow>

                  <InspectorRow icon="eye" label="Reduce Transparency">
                    <GSwitch
                      checked={reduceTransparency()}
                      onChange={(v) => reduceTransparency.set(v)}
                    />
                  </InspectorRow>

                  <InspectorRow icon="accessibility" label="VoiceOver">
                    <GSwitch
                      checked={voiceOver()}
                      onChange={(v) => voiceOver.set(v)}
                    />
                  </InspectorRow>

                  <InspectorRow icon="gauge" label="Slow Animations" isLast>
                    <GSwitch
                      checked={slowAnimations()}
                      onChange={(v) => slowAnimations.set(v)}
                    />
                  </InspectorRow>
                </GroupedCard>

                <GroupedCard>
                  <InspectorRow icon="volume" label="Sound">
                    <View style={{ width: 112 }}>
                      <GSlider
                        min={0}
                        max={100}
                        value={soundLevel()}
                        onChange={(v) => soundLevel.set(v)}
                      />
                    </View>
                  </InspectorRow>

                  <InspectorRow icon="headphones" label="Output">
                    <GSelect
                      value={audioOutput()}
                      items={AUDIO_OUTPUT_ITEMS}
                      onChange={(v) => {
                        if (v) audioOutput.set(v);
                      }}
                    />
                  </InspectorRow>

                  <InspectorRow icon="mic" label="Input" isLast>
                    <GSelect
                      value={audioInput()}
                      items={AUDIO_INPUT_ITEMS}
                      onChange={(v) => {
                        if (v) audioInput.set(v);
                      }}
                    />
                  </InspectorRow>
                </GroupedCard>
              </Scroll>
            )}

            {tab === "info" && (
              <Scroll style={{ flex: 1 }}>
                <View style={{ marginBottom: 14 }}>
                  <GSegmented<InfoSubTab>
                    value={infoSubTab}
                    options={[
                      { value: "info", label: "Info" },
                      { value: "apps", label: "Apps" },
                      { value: "profiles", label: "Profiles" },
                    ]}
                    onChange={(v) => {
                      infoSubTab.set(v);
                      if (v === "apps") refreshInstalledApps();
                    }}
                  />
                </View>

                {infoSubTab() === "info" && dev && (
                  <View>
                    <GroupedCard style={{ marginBottom: 12 }}>
                      <InspectorRow label="Name">
                        <Text style={{ fontSize: 12.5, color: colors.muted }}>
                          {dev.name}
                        </Text>
                      </InspectorRow>
                      <InspectorRow label="OS" isLast>
                        <Text style={{ fontSize: 12.5, color: colors.muted }}>
                          {`${dev.osName} ${dev.osVersion}`}
                        </Text>
                      </InspectorRow>
                    </GroupedCard>

                    <GroupedCard style={{ marginBottom: 16 }}>
                      <InspectorRow label="Model">
                        <Text style={{ fontSize: 12.5, color: colors.muted }}>
                          {dev.model}
                        </Text>
                      </InspectorRow>
                      <InspectorRow label="UDID" isLast>
                        <Text style={{ fontSize: 11.5, color: colors.muted }}>
                          {shortUdid(dev.udid)}
                        </Text>
                      </InspectorRow>
                    </GroupedCard>

                    <Text
                      style={{
                        fontSize: 11.5,
                        fontWeight: "600",
                        color: colors.muted,
                        marginBottom: 8,
                        paddingHorizontal: 4,
                      }}
                    >
                      Paired Simulators
                    </Text>
                    <GroupedCard style={{ marginBottom: 16 }}>
                      <View
                        style={{
                          height: 104,
                          alignItems: "center",
                          justifyContent: "center",
                          padding: 12,
                        }}
                      >
                        <Text style={{ fontSize: 12, color: colors.faint }}>
                          No Paired Watch Simulators
                        </Text>
                      </View>
                      <View
                        style={{
                          flexDirection: "row",
                          borderTopWidth: 1,
                          borderTopColor: colors.line,
                          paddingHorizontal: 8,
                          height: 28,
                          alignItems: "center",
                          gap: 6,
                        }}
                      >
                        <View
                          role="button"
                          onPress={() =>
                            openCreateWithModel("Apple Watch Series 10", "27.3")
                          }
                          style={{
                            width: 22,
                            height: 22,
                            borderRadius: 6,
                            alignItems: "center",
                            justifyContent: "center",
                            ...pressTransition("background-color"),
                          }}
                          hoverStyle={hovered()}
                          activeStyle={pressSink(0.9).activeStyle}
                        >
                          <Icon name="plus" size={13} tint={colors.text} />
                        </View>
                        <View
                          style={{
                            width: 1,
                            height: 12,
                            backgroundColor: colors.line,
                          }}
                        />
                        <View
                          style={{
                            width: 22,
                            height: 22,
                            alignItems: "center",
                            justifyContent: "center",
                            opacity: 0.4,
                          }}
                        >
                          <Icon name="minus" size={13} tint={colors.muted} />
                        </View>
                      </View>
                    </GroupedCard>

                    <View style={{ alignItems: "center" }}>
                      <GButton
                        label="Edit Visibility"
                        size="sm"
                        onPress={handleToggleVisibility}
                      />
                    </View>
                  </View>
                )}

                {infoSubTab() === "apps" && (
                  <View style={{ gap: 10 }}>
                    <View
                      style={{
                        flexDirection: "row",
                        alignItems: "center",
                        justifyContent: "space-between",
                        gap: 8,
                      }}
                    >
                      <View style={{ flex: 1 }}>
                        <GInput
                          value={appSearchQuery()}
                          placeholder={`Filter ${installedApps().length} apps...`}
                          onChange={(v) => appSearchQuery.set(v)}
                        />
                      </View>
                      <GButton
                        label=""
                        icon="refresh"
                        size="sm"
                        onPress={refreshInstalledApps}
                      />
                    </View>

                    {installedApps().length === 0 ? (
                      <GroupedCard>
                        <View
                          style={{
                            padding: 18,
                            alignItems: "center",
                            gap: 10,
                          }}
                        >
                          <Text
                            style={{
                              fontSize: 12,
                              color: colors.faint,
                              textAlign: "center",
                            }}
                          >
                            No mounted runtime found for this simulator.
                          </Text>
                          <GButton
                            label="Install IPSW Runtime..."
                            icon="download"
                            size="sm"
                            onPress={openRuntimeInstaller}
                          />
                        </View>
                      </GroupedCard>
                    ) : filteredApps().length === 0 ? (
                      <GroupedCard>
                        <View style={{ padding: 18, alignItems: "center" }}>
                          <Text style={{ fontSize: 12, color: colors.faint }}>
                            No matching apps
                          </Text>
                        </View>
                      </GroupedCard>
                    ) : (
                      <GroupedCard>
                        {filteredApps()
                          .slice(0, 80)
                          .map((app, idx, arr) => (
                            <View
                              style={{
                                flexDirection: "row",
                                alignItems: "center",
                                justifyContent: "space-between",
                                paddingHorizontal: 12,
                                paddingVertical: 8,
                                borderBottomWidth:
                                  idx === arr.length - 1 ? 0 : 1,
                                borderBottomColor: colors.line,
                                gap: 8,
                              }}
                            >
                              <View style={{ flex: 1 }}>
                                <Text
                                  style={{
                                    fontSize: 12.5,
                                    fontWeight: "500",
                                    color: colors.text,
                                  }}
                                >
                                  {app.name}
                                </Text>
                                <Text
                                  style={{
                                    fontSize: 10.5,
                                    color: colors.muted,
                                    marginTop: 1,
                                  }}
                                >
                                  {app.bundleId}
                                </Text>
                              </View>
                              {app.version ? (
                                <Text
                                  style={{
                                    fontSize: 10.5,
                                    color: colors.faint,
                                  }}
                                >
                                  {app.version}
                                </Text>
                              ) : null}
                            </View>
                          ))}
                        {filteredApps().length > 80 && (
                          <View
                            style={{
                              paddingHorizontal: 12,
                              paddingVertical: 8,
                              borderTopWidth: 1,
                              borderTopColor: colors.line,
                              alignItems: "center",
                            }}
                          >
                            <Text style={{ fontSize: 11, color: colors.faint }}>
                              Showing 80 of {filteredApps().length} apps — use
                              filter to narrow
                            </Text>
                          </View>
                        )}
                      </GroupedCard>
                    )}
                  </View>
                )}

                {infoSubTab() === "profiles" && (
                  <GroupedCard>
                    <View style={{ padding: 20, alignItems: "center" }}>
                      <Text style={{ fontSize: 12, color: colors.faint }}>
                        No Provisioning Profiles Installed
                      </Text>
                    </View>
                  </GroupedCard>
                )}
              </Scroll>
            )}

            {tab === "logs" && (
              <View style={{ flex: 1 }}>
                <View
                  style={{
                    flexDirection: "row",
                    alignItems: "center",
                    justifyContent: "space-between",
                    marginBottom: 10,
                  }}
                >
                  <Text
                    style={{
                      fontSize: 12.5,
                      fontWeight: "600",
                      color: colors.text,
                    }}
                  >
                    Console ({st.consoleLines.length})
                  </Text>
                  <GButton
                    label="Clear"
                    size="sm"
                    onPress={() => {
                      state.set(
                        parseState(EmulatorNative.clearLogs(), state())
                      );
                    }}
                  />
                </View>
                <Scroll
                  style={{
                    flex: 1,
                    backgroundColor: colors.inset,
                    borderRadius: 10,
                    borderCurve: "continuous",
                    borderWidth: 1,
                    borderColor: colors.border,
                    padding: 8,
                  }}
                >
                  {st.consoleLines.length === 0 ? (
                    <Text style={{ fontSize: 11, color: colors.muted }}>
                      No logs yet. Press Play to boot iOS 27.3.
                    </Text>
                  ) : (
                    st.consoleLines.map((line: string) => (
                      <Text
                        style={{
                          fontSize: 10.5,
                          color: colors.code,
                          marginBottom: 3,
                        }}
                      >
                        {line}
                      </Text>
                    ))
                  )}
                </Scroll>
              </View>
            )}
          </View>
            );
          }}
        </ResizablePanel>
      </ResizablePanelGroup>

      {/* CREATE SIMULATOR DIALOG (nsh/base Dialog + GInput + GSelect + GButton) */}
      <Dialog
        open={showCreateDialog()}
        animation="fade"
        onCancel={() => showCreateDialog.set(false)}
        onOpenChange={(e) => {
          if (!e.open) showCreateDialog.set(false);
        }}
        backdropStyle={{ backgroundColor: colors.scrim }}
        style={{ margin: "auto", width: 500, maxWidth: "90%" }}
        accessibilityLabel="New Simulator"
      >
        <View
          style={{
            backgroundColor: colors.surface,
            borderRadius: 16,
            borderCurve: "continuous",
            padding: 18,
            borderWidth: 1,
            borderColor: colors.border,
            boxShadow: finish.menu.boxShadow,
          }}
        >
          <GroupedCard style={{ marginBottom: 16 }}>
            <InspectorRow label="Name:">
              <View style={{ width: 220 }}>
                <GInput
                  value={newName()}
                  placeholder="iPhone 18 Pro"
                  onChange={(v) => newName.set(v)}
                />
              </View>
            </InspectorRow>
            <InspectorRow label="OS Version:">
              <View
                style={{
                  flexDirection: "row",
                  alignItems: "center",
                  gap: 6,
                }}
              >
                <GSelect
                  value={newOsVersion()}
                  items={osVersionItems()}
                  onChange={(v) => {
                    if (v) newOsVersion.set(v);
                  }}
                />
                <GButton
                  label="Install .ipsw..."
                  icon="download"
                  size="xs"
                  onPress={() => {
                    showCreateDialog.set(false);
                    openRuntimeInstaller();
                  }}
                />
              </View>
            </InspectorRow>
            <InspectorRow label="Model:" isLast>
              <GSelect
                value={newModel()}
                items={MODEL_ITEMS}
                onChange={(v) => {
                  if (v) {
                    newModel.set(v);
                    newName.set(v);
                  }
                }}
              />
            </InspectorRow>
          </GroupedCard>

          <View
            style={{ flexDirection: "row", justifyContent: "flex-end", gap: 8 }}
          >
            <GButton
              label="Cancel"
              onPress={() => showCreateDialog.set(false)}
            />
            <GButton
              label="Create"
              variant="primary"
              onPress={handleCreateSubmit}
            />
          </View>
        </View>
      </Dialog>

      {/* RENAME DIALOG */}
      <Dialog
        open={showRenameDialog()}
        animation="fade"
        onCancel={() => showRenameDialog.set(false)}
        onOpenChange={(e) => {
          if (!e.open) showRenameDialog.set(false);
        }}
        backdropStyle={{ backgroundColor: colors.scrim }}
        style={{ margin: "auto", width: 360, maxWidth: "90%" }}
        accessibilityLabel="Rename Simulator"
      >
        <View
          style={{
            backgroundColor: colors.surface,
            borderRadius: 16,
            borderCurve: "continuous",
            padding: 18,
            borderWidth: 1,
            borderColor: colors.border,
            boxShadow: finish.menu.boxShadow,
            gap: 14,
          }}
        >
          <Text style={{ fontSize: 14, fontWeight: "600", color: colors.text }}>
            Rename Simulator
          </Text>
          <GInput
            value={renameText()}
            placeholder="Simulator name"
            onChange={(v) => renameText.set(v)}
          />
          <View
            style={{ flexDirection: "row", justifyContent: "flex-end", gap: 8 }}
          >
            <GButton
              label="Cancel"
              onPress={() => showRenameDialog.set(false)}
            />
            <GButton
              label="Rename"
              variant="primary"
              onPress={handleRenameSubmit}
            />
          </View>
        </View>
      </Dialog>

      {/* RESET ALERT DIALOG */}
      <Dialog
        open={showResetDialog()}
        animation="fade"
        onCancel={() => showResetDialog.set(false)}
        onOpenChange={(e) => {
          if (!e.open) showResetDialog.set(false);
        }}
        backdropStyle={{ backgroundColor: colors.scrim }}
        style={{ margin: "auto", width: 380, maxWidth: "90%" }}
        role="alertdialog"
        accessibilityLabel="Reset Content and Settings"
      >
        <View
          style={{
            backgroundColor: colors.surface,
            borderRadius: 16,
            borderCurve: "continuous",
            padding: 18,
            borderWidth: 1,
            borderColor: colors.border,
            boxShadow: finish.menu.boxShadow,
            gap: 14,
          }}
        >
          <Text style={{ fontSize: 14, fontWeight: "600", color: colors.text }}>
            Reset Content and Settings?
          </Text>
          <Text style={{ fontSize: 12.5, color: colors.muted }}>
            Erase all user data in {selectedDevice()?.name ?? "this simulator"}'s sandbox?
          </Text>
          <View
            style={{ flexDirection: "row", justifyContent: "flex-end", gap: 8 }}
          >
            <GButton
              label="Cancel"
              onPress={() => showResetDialog.set(false)}
            />
            <GButton
              label="Reset"
              variant="destructive"
              onPress={handleResetConfirm}
            />
          </View>
        </View>
      </Dialog>

      {/* REMOVE ALERT DIALOG */}
      <Dialog
        open={showRemoveDialog()}
        animation="fade"
        onCancel={() => showRemoveDialog.set(false)}
        onOpenChange={(e) => {
          if (!e.open) showRemoveDialog.set(false);
        }}
        backdropStyle={{ backgroundColor: colors.scrim }}
        style={{ margin: "auto", width: 360, maxWidth: "90%" }}
        role="alertdialog"
        accessibilityLabel="Remove Simulator"
      >
        <View
          style={{
            backgroundColor: colors.surface,
            borderRadius: 16,
            borderCurve: "continuous",
            padding: 18,
            borderWidth: 1,
            borderColor: colors.border,
            boxShadow: finish.menu.boxShadow,
            gap: 14,
          }}
        >
          <Text style={{ fontSize: 14, fontWeight: "600", color: colors.text }}>
            Remove Simulator?
          </Text>
          <Text style={{ fontSize: 12.5, color: colors.muted }}>
            Remove "{selectedDevice()?.name ?? ""}" from the simulator list?
          </Text>
          <View
            style={{ flexDirection: "row", justifyContent: "flex-end", gap: 8 }}
          >
            <GButton
              label="Cancel"
              onPress={() => showRemoveDialog.set(false)}
            />
            <GButton
              label="Remove"
              variant="destructive"
              onPress={handleRemoveConfirm}
            />
          </View>
        </View>
      </Dialog>

      {/* CLEAR ALL SIMULATORS DIALOG */}
      <Dialog
        open={showClearAllDialog()}
        animation="fade"
        onCancel={() => showClearAllDialog.set(false)}
        onOpenChange={(e) => {
          if (!e.open) showClearAllDialog.set(false);
        }}
        backdropStyle={{ backgroundColor: colors.scrim }}
        style={{ margin: "auto", width: 380, maxWidth: "90%" }}
        role="alertdialog"
        accessibilityLabel="Clear All Simulator Data"
      >
        <View
          style={{
            backgroundColor: colors.surface,
            borderRadius: 16,
            borderCurve: "continuous",
            padding: 18,
            borderWidth: 1,
            borderColor: colors.border,
            boxShadow: finish.menu.boxShadow,
            gap: 14,
          }}
        >
          <Text style={{ fontSize: 14, fontWeight: "600", color: colors.text }}>
            Clear All Simulator Data?
          </Text>
          <Text style={{ fontSize: 12.5, color: colors.muted }}>
            This stops any running simulator and removes all saved simulators
            and their user data directories. Installed IPSW runtimes are kept.
          </Text>
          <View
            style={{ flexDirection: "row", justifyContent: "flex-end", gap: 8 }}
          >
            <GButton
              label="Cancel"
              onPress={() => showClearAllDialog.set(false)}
            />
            <GButton
              label="Clear All"
              variant="destructive"
              onPress={handleClearAllDataConfirm}
            />
          </View>
        </View>
      </Dialog>

      {/* IPSW RUNTIME INSTALLER DIALOG */}
      <Dialog
        open={showRuntimeDialog()}
        animation="fade"
        onCancel={() => showRuntimeDialog.set(false)}
        onOpenChange={(e) => {
          if (!e.open) showRuntimeDialog.set(false);
        }}
        backdropStyle={{ backgroundColor: colors.scrim }}
        style={{ margin: "auto", width: 600, maxWidth: "94%" }}
        accessibilityLabel="IPSW Runtime Installer"
      >
        {() => {
          const ist = installState();
          const rtList = runtimes();
          const tab = runtimeSourceTab();
          const officialList = officialIpsws();
          return (
            <View
              style={{
                backgroundColor: colors.surface,
                borderRadius: 16,
                borderCurve: "continuous",
                padding: 18,
                borderWidth: 1,
                borderColor: colors.border,
                boxShadow: finish.menu.boxShadow,
                gap: 12,
              }}
            >
              <View
                style={{
                  flexDirection: "row",
                  alignItems: "center",
                  justifyContent: "space-between",
                }}
              >
                <View
                  style={{ flexDirection: "row", alignItems: "center", gap: 8 }}
                >
                  <Icon name="hard-drive" size={16} tint={colors.accent} />
                  <Text
                    style={{
                      fontSize: 14.5,
                      fontWeight: "600",
                      color: colors.text,
                    }}
                  >
                    IPSW Runtimes
                  </Text>
                </View>
                <GBadge
                  label={`${rtList.length} installed`}
                  tone={rtList.length > 0 ? "up" : "neutral"}
                />
              </View>

              <GSegmented
                value={runtimeSourceTab}
                options={[
                  { value: "official", label: "Official Apple IPSW" },
                  { value: "local", label: "Local .ipsw File" },
                ]}
                onChange={(v) =>
                  runtimeSourceTab.set(v as "official" | "local")
                }
              />

              {tab === "official" ? (
                <GroupedCard>
                  <View style={{ padding: 12, gap: 10 }}>
                    <View
                      style={{
                        flexDirection: "row",
                        alignItems: "center",
                        justifyContent: "space-between",
                        gap: 8,
                      }}
                    >
                      <GSegmented
                        size="small"
                        value={officialDeviceFilter}
                        options={[
                          { value: "all", label: "All" },
                          { value: "iphone", label: "iPhone" },
                          { value: "duo", label: "Duo" },
                          { value: "watch", label: "Watch" },
                        ]}
                        onChange={(v) => {
                          officialDeviceFilter.set(
                            v as "all" | "iphone" | "duo" | "watch"
                          );
                          refreshOfficialIpsws(false);
                        }}
                      />
                      <GButton
                        label={refreshingOfficial() ? "Fetching..." : "Fetch ipsw.me"}
                        icon="refresh"
                        size="xs"
                        disabled={refreshingOfficial()}
                        onPress={() => refreshOfficialIpsws(true)}
                      />
                    </View>

                    <Scroll style={{ maxHeight: 220 }}>
                      {officialList.length === 0 ? (
                        <View style={{ padding: 18, alignItems: "center" }}>
                          <Text style={{ fontSize: 12, color: colors.faint }}>
                            No matching official IPSW firmware found.
                          </Text>
                        </View>
                      ) : (
                        officialList.map((item, idx) => {
                          const hasPartial =
                            item.downloadedBytes > 0 &&
                            (item.fileSize === 0 ||
                              item.downloadedBytes < item.fileSize);
                          const dlLabel = item.installed
                            ? "Reinstall"
                            : hasPartial
                              ? "Resume"
                              : "Download & Install";
                          return (
                            <View
                              style={{
                                flexDirection: "row",
                                alignItems: "center",
                                justifyContent: "space-between",
                                paddingVertical: 9,
                                paddingHorizontal: 4,
                                borderBottomWidth:
                                  idx === officialList.length - 1 ? 0 : 1,
                                borderBottomColor: colors.line,
                                gap: 10,
                              }}
                            >
                              <View style={{ flex: 1, gap: 2 }}>
                                <View
                                  style={{
                                    flexDirection: "row",
                                    alignItems: "center",
                                    gap: 6,
                                  }}
                                >
                                  <Text
                                    style={{
                                      fontSize: 12.5,
                                      fontWeight: "600",
                                      color: colors.text,
                                    }}
                                  >
                                    {`${item.deviceName} · ${item.osName} ${item.version}`}
                                  </Text>
                                  <GBadge label={item.buildId} tone="neutral" />
                                  {item.verified && (
                                    <GBadge label="Verified" tone="up" />
                                  )}
                                  {item.installed && (
                                    <GBadge label="Installed" tone="info" dot />
                                  )}
                                </View>
                                <Text
                                  style={{
                                    fontSize: 11,
                                    color: colors.muted,
                                  }}
                                >
                                  {hasPartial
                                    ? `${item.deviceId} · ${formatSizeBytes(item.downloadedBytes)} / ${formatSizeBytes(item.fileSize)} downloaded`
                                    : `${item.deviceId} · ${formatSizeBytes(item.fileSize)} · Apple CDN`}
                                </Text>
                              </View>
                              <GButton
                                label={dlLabel}
                                icon="download"
                                variant={item.installed ? "secondary" : "primary"}
                                size="xs"
                                disabled={ist.active}
                                onPress={() => handleDownloadOfficialIpsw(item)}
                              />
                            </View>
                          );
                        })
                      )}
                    </Scroll>
                  </View>
                </GroupedCard>
              ) : (
                <GroupedCard>
                  <View style={{ padding: 12, gap: 10 }}>
                    <Text
                      style={{
                        fontSize: 12,
                        fontWeight: "600",
                        color: colors.text,
                      }}
                    >
                      Install from Local .ipsw Firmware
                    </Text>
                    <View
                      style={{
                        flexDirection: "row",
                        alignItems: "center",
                        gap: 8,
                      }}
                    >
                      <View style={{ flex: 1 }}>
                        <GInput
                          value={ipswPathInput()}
                          placeholder="/path/to/iPhone14,8_27.3_24C69_Restore.ipsw"
                          onChange={(v) => ipswPathInput.set(v)}
                        />
                      </View>
                      <GButton
                        label="Browse..."
                        icon="folder"
                        size="sm"
                        disabled={ist.active}
                        onPress={handlePickIpsw}
                      />
                      <GButton
                        label={ist.active ? "Installing..." : "Install"}
                        icon="download"
                        variant="primary"
                        size="sm"
                        disabled={ist.active || !ipswPathInput().trim()}
                        onPress={handleStartInstallIpsw}
                      />
                    </View>
                  </View>
                </GroupedCard>
              )}

              {(ist.active || ist.phase.length > 0) && (
                <GroupedCard>
                  <View style={{ padding: 12, gap: 6 }}>
                    <View
                      style={{
                        flexDirection: "row",
                        alignItems: "center",
                        justifyContent: "space-between",
                      }}
                    >
                      <Text
                        style={{
                          fontSize: 12,
                          fontWeight: "600",
                          color: ist.error ? colors.danger : colors.text,
                        }}
                      >
                        {ist.phase || "Working"}
                      </Text>
                      <View
                        style={{
                          flexDirection: "row",
                          alignItems: "center",
                          gap: 8,
                        }}
                      >
                        <Text
                          style={{
                            fontSize: 11,
                            color: colors.muted,
                            fontVariant: ["tabular-nums"],
                          }}
                        >
                          {Math.round(ist.progress * 100)}%
                        </Text>
                        {ist.active && (
                          <GButton
                            label="Pause"
                            size="xs"
                            variant="secondary"
                            onPress={handleCancelInstall}
                          />
                        )}
                      </View>
                    </View>
                    <GProgress
                      value={ist.progress}
                      tone={
                        ist.error
                          ? "down"
                          : ist.progress >= 1
                            ? "up"
                            : "primary"
                      }
                    />
                    {ist.detail ? (
                      <Text
                        style={{
                          fontSize: 11,
                          color: ist.error ? colors.danger : colors.muted,
                        }}
                      >
                        {ist.detail}
                      </Text>
                    ) : null}
                  </View>
                </GroupedCard>
              )}

              {/* Installed Runtimes List */}
              <View style={{ gap: 6 }}>
                <Text
                  style={{
                    fontSize: 11.5,
                    fontWeight: "600",
                    color: colors.muted,
                    paddingHorizontal: 4,
                  }}
                >
                  Installed Runtimes
                </Text>
                <GroupedCard>
                  {rtList.length === 0 ? (
                    <View style={{ padding: 16, alignItems: "center" }}>
                      <Text style={{ fontSize: 12, color: colors.faint }}>
                        No iOS runtimes installed yet.
                      </Text>
                    </View>
                  ) : (
                    <Scroll style={{ maxHeight: 150 }}>
                      {rtList.map((rt, idx) => (
                        <View
                          style={{
                            flexDirection: "row",
                            alignItems: "center",
                            justifyContent: "space-between",
                            paddingHorizontal: 12,
                            paddingVertical: 9,
                            borderBottomWidth:
                              idx === rtList.length - 1 ? 0 : 1,
                            borderBottomColor: colors.line,
                            gap: 10,
                          }}
                        >
                          <View style={{ flex: 1, gap: 2 }}>
                            <View
                              style={{
                                flexDirection: "row",
                                alignItems: "center",
                                gap: 6,
                              }}
                            >
                              <Text
                                style={{
                                  fontSize: 12.5,
                                  fontWeight: "600",
                                  color: colors.text,
                                }}
                              >
                                {`${rt.osName} ${rt.osVersion} (${rt.buildVersion})`}
                              </Text>
                              <GBadge
                                label={rt.ready ? "Ready" : "Unmounted"}
                                tone={rt.ready ? "up" : "warn"}
                                dot
                              />
                            </View>
                            <Text
                              style={{
                                fontSize: 10.5,
                                color: colors.muted,
                              }}
                            >
                              {rt.rootDir
                                ? rt.rootDir
                                : `${rt.productType} · ${rt.osMount}`}
                            </Text>
                          </View>
                          <GButton
                            label="Remove"
                            icon="trash"
                            variant="destructive"
                            size="xs"
                            disabled={ist.active}
                            onPress={() => handleRemoveRuntime(rt)}
                          />
                        </View>
                      ))}
                    </Scroll>
                  )}
                </GroupedCard>
              </View>

              <View
                style={{
                  flexDirection: "row",
                  justifyContent: "space-between",
                  alignItems: "center",
                }}
              >
                <GButton
                  label="Refresh"
                  icon="refresh"
                  size="sm"
                  onPress={() => {
                    refreshRuntimes();
                    refreshOfficialIpsws(false);
                  }}
                />
                <GButton
                  label="Done"
                  variant="primary"
                  onPress={() => showRuntimeDialog.set(false)}
                />
              </View>
            </View>
          );
        }}
      </Dialog>

      {/* NSH BASE TOASTER */}
      <GToaster />
    </View>
  );
}

mount(() => (
  <Window
    id="main"
    title="Harmonios Emulator"
    titleBar={{ style: "hidden", height: 42 }}
    defaultSize={{ width: 1120, height: 760 }}
    minSize={{ width: 340, height: 560 }}
  >
    {App}
  </Window>
));
