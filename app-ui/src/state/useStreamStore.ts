import { invoke } from '@tauri-apps/api/core';
import { create } from 'zustand';
import type {
  CameraCapabilities,
  CameraPropertyId,
  DiscoveredCamera,
  FramePayload,
  LutSummary,
  PipelineTelemetry,
  SystemConfig,
} from '../types/ipc';
import { decodeFramePacket, releaseFrameUrls, rotateFrameUrls } from '../services/framePacket';

export type InspectorTab = 'camera' | 'color' | 'system';

export const BUILTIN_LUTS = [
  ['neutral', 'Neutral (Bypass)'],
  ['rec709_crisp', 'Rec.709 Crisp'],
  ['teal_orange', 'Cinematic Teal & Orange'],
  ['kodak_2383_warm', 'Warm Kodak 2383'],
  ['fuji_eterna', 'Fujifilm Eterna Cinema'],
  ['classic_chrome', 'Classic Chrome Documentary'],
  ['sony_s_cinetone', 'S-Cinetone Natural Skin'],
  ['golden_hour', 'Golden Hour Amber'],
  ['bleach_bypass', 'Silver Bleach Bypass'],
  ['monochrome_acros', 'Monochrome Acros'],
] as const;

export interface LutUiConfig {
  presetOrCube: string;
  isCustomCube: boolean;
  customLabel: string | null;
  intensity: number;
  mirror: boolean;
  flip: boolean;
  crop: number;
}

export interface StreamStore {
  cameras: DiscoveredCamera[];
  selectedCameraId: string;
  capabilities: CameraCapabilities | null;
  telemetry: PipelineTelemetry | null;
  activeTab: InspectorTab;
  gradedFrameUrl: string | null;
  ungradedFrameUrl: string | null;
  showThirdsGrid: boolean;
  splitEnabled: boolean;
  splitRatio: number;
  focusReticle: { x: number; y: number; key: number } | null;
  lutConfig: LutUiConfig;
  activeLutSummary: LutSummary | null;
  systemConfig: SystemConfig;
  shutterRuleAuto: boolean;
  cleanOutputMode: boolean;
  busy: boolean;
  error: string | null;

  setActiveTab: (tab: InspectorTab) => void;
  setShowThirdsGrid: (show: boolean) => void;
  setSplitEnabled: (enabled: boolean) => Promise<void>;
  setSplitRatio: (ratio: number) => void;
  setCleanOutputMode: (enabled: boolean) => void;
  clearError: () => void;

  refreshCameras: () => Promise<void>;
  connectCamera: (cameraId: string) => Promise<void>;
  disconnectCamera: () => Promise<void>;
  toggleStream: () => Promise<void>;
  pollFrame: () => Promise<void>;
  pollTelemetry: () => Promise<void>;
  setCameraProperty: (property: CameraPropertyId, rawValue: number) => Promise<void>;
  setShutterRuleAuto: (enabled: boolean) => Promise<void>;
  triggerAutofocus: (
    x?: number,
    y?: number,
    reticleX?: number,
    reticleY?: number,
  ) => Promise<void>;
  resetToWholeAreaAf: () => Promise<void>;
  driveFocus: (step: number) => Promise<void>;
  updateLutConfig: (patch: Partial<LutUiConfig>) => Promise<void>;
  loadCustomCube: (cubeText: string, fileName: string) => Promise<void>;
  updateSystemConfig: (patch: Partial<SystemConfig>) => Promise<void>;
  setHdmiInput: (deviceId: string | null) => Promise<void>;
  restoreSavedSettings: () => Promise<void>;
}

const DEFAULT_LUT_CONFIG: LutUiConfig = {
  presetOrCube: 'neutral',
  isCustomCube: false,
  customLabel: null,
  intensity: 1.0,
  mirror: false,
  flip: false,
  crop: 1.0,
};

// Settings live in TruongStream's own folder (settings.json), so they survive updates. Earlier
// versions kept them in the web view's storage under these keys; they're moved once and the
// old copy is removed 30 days later.
const LEGACY_SETTINGS_KEY = 'truongstream.settings.v1';
const LEGACY_CUBE_KEY = 'truongstream.customCube.v1';
const LEGACY_MOVED_KEY = 'truongstream.settings.movedAt';
const LEGACY_KEEP_MS = 30 * 24 * 60 * 60 * 1000;
const SAVE_DELAY_MS = 400;

interface SavedSettings {
  lut: LutUiConfig;
  system: SystemConfig;
}

interface StoredSettings {
  lut?: Partial<LutUiConfig>;
  system?: SystemConfig;
  cube?: string;
}

function toSaved(stored: StoredSettings | null): SavedSettings | null {
  if (!stored?.lut || !stored.system) return null;
  const lut = { ...DEFAULT_LUT_CONFIG, ...stored.lut };
  if (lut.isCustomCube) {
    if (stored.cube) {
      lut.presetOrCube = stored.cube;
    } else {
      Object.assign(lut, { presetOrCube: 'neutral', isCustomCube: false, customLabel: null });
    }
  }
  return { lut, system: stored.system };
}

function readLegacySettings(): StoredSettings | null {
  try {
    const raw = window.localStorage.getItem(LEGACY_SETTINGS_KEY);
    if (!raw) return null;
    const parsed = JSON.parse(raw) as StoredSettings;
    const cube = window.localStorage.getItem(LEGACY_CUBE_KEY);
    return cube ? { ...parsed, cube } : parsed;
  } catch {
    return null;
  }
}

/** Drops the web view's old copy once it has been kept for 30 days after the move. */
function forgetLegacySettingsWhenDue(): void {
  try {
    const movedAt = Number(window.localStorage.getItem(LEGACY_MOVED_KEY));
    if (movedAt > 0 && Date.now() - movedAt > LEGACY_KEEP_MS) {
      window.localStorage.removeItem(LEGACY_SETTINGS_KEY);
      window.localStorage.removeItem(LEGACY_CUBE_KEY);
      window.localStorage.removeItem(LEGACY_MOVED_KEY);
    }
  } catch {
    // Storage unavailable: nothing to clean up.
  }
}

/**
 * The saved settings from TruongStream's folder. On the first start of this version they come
 * from the web view's storage instead and are written to the folder; the old copy stays (unused)
 * for 30 days in case the move needs undoing.
 */
async function loadSettings(): Promise<SavedSettings | null> {
  let stored = await invoke<StoredSettings | null>('load_stream_settings').catch(() => null);
  if (!stored) {
    const legacy = readLegacySettings();
    if (legacy && toSaved(legacy)) {
      const { cube, ...small } = legacy;
      try {
        await invoke('save_stream_settings', { settings: small, cube: cube ?? null });
        window.localStorage.setItem(LEGACY_MOVED_KEY, String(Date.now()));
      } catch {
        // Not moved this time (folder unwritable): use the old copy and try again next start.
      }
      stored = legacy;
    }
  } else {
    forgetLegacySettingsWhenDue();
  }
  return toSaved(stored);
}

let pendingSave: { timer: ReturnType<typeof setTimeout>; cube: string | null } | null = null;

/**
 * Saves after a short pause, so dragging a slider writes the file once. A changed custom cube
 * is carried to the next write even if a slider move replaces the pending save.
 */
function saveSettings(lut: LutUiConfig, system: SystemConfig, cubeChanged = false): void {
  const cube =
    cubeChanged && lut.isCustomCube ? lut.presetOrCube : (pendingSave?.cube ?? null);
  if (pendingSave) clearTimeout(pendingSave.timer);
  // The custom cube text is stored once on its own, so slider moves only rewrite the small entry.
  const small: SavedSettings = {
    lut: lut.isCustomCube ? { ...lut, presetOrCube: '' } : lut,
    system,
  };
  const timer = setTimeout(() => {
    pendingSave = null;
    invoke('save_stream_settings', { settings: small, cube }).catch(() => {
      // Folder unwritable: settings just won't survive a restart.
    });
  }, SAVE_DELAY_MS);
  pendingSave = { timer, cube };
}

function findShutterForFps(caps: CameraCapabilities | null, fpsCap: number): number | null {
  const opts = caps?.properties.shutter_speed?.allowed_values ?? [];
  const preferred = fpsCap <= 30 ? ['1/60', '1/50'] : ['1/125', '1/120', '1/100'];
  for (const label of preferred) {
    const found = opts.find((v) => v.label === label);
    if (found) return found.raw;
  }
  return null;
}

export const useStreamStore = create<StreamStore>((set, get) => ({
  cameras: [],
  selectedCameraId: '',
  capabilities: null,
  telemetry: null,
  activeTab: 'camera',
  gradedFrameUrl: null,
  ungradedFrameUrl: null,
  showThirdsGrid: false,
  splitEnabled: false,
  splitRatio: 0.5,
  focusReticle: null,
  lutConfig: DEFAULT_LUT_CONFIG,
  activeLutSummary: null,
  systemConfig: {
    resolution: '1080p',
    fpsCap: 60,
    autoSleepSensor: true,
  },
  shutterRuleAuto: false,
  cleanOutputMode: false,
  busy: false,
  error: null,

  setActiveTab: (activeTab) => set({ activeTab }),
  setShowThirdsGrid: (showThirdsGrid) => set({ showThirdsGrid }),
  setSplitRatio: (ratio) => {
    if (!Number.isFinite(ratio)) return;
    set({ splitRatio: Math.max(0.05, Math.min(0.95, ratio)) });
  },
  setCleanOutputMode: (cleanOutputMode) => set({ cleanOutputMode }),
  clearError: () => set({ error: null }),

  setSplitEnabled: async (enabled) => {
    set({ splitEnabled: enabled });
    await invoke('set_split_preview', { enabled }).catch(() => {});
  },

  refreshCameras: async () => {
    try {
      const cameras = await invoke<DiscoveredCamera[]>('list_cameras');
      const prev = get().selectedCameraId;
      const nextId = cameras.some((c) => c.id === prev) ? prev : (cameras[0]?.id ?? '');
      set({ cameras, selectedCameraId: nextId, error: null });
    } catch (err) {
      set({ error: err instanceof Error ? err.message : String(err) });
    }
  },

  connectCamera: async (cameraId) => {
    if (!cameraId) return;
    set({ busy: true, error: null, selectedCameraId: cameraId });
    try {
      const capabilities = await invoke<CameraCapabilities>('connect_camera', { cameraId });
      await invoke('start_stream');
      set({ capabilities, busy: false });
      await get().pollTelemetry();
    } catch (err) {
      set({
        busy: false,
        error: err instanceof Error ? err.message : String(err),
      });
    }
  },

  disconnectCamera: async () => {
    set({ busy: true, error: null });
    try {
      await invoke('disconnect_camera');
      set({
        capabilities: null,
        gradedFrameUrl: null,
        ungradedFrameUrl: null,
        focusReticle: null,
        shutterRuleAuto: false,
        busy: false,
      });
      releaseFrameUrls();
      await get().pollTelemetry();
    } catch (err) {
      set({ busy: false, error: err instanceof Error ? err.message : String(err) });
    }
  },

  toggleStream: async () => {
    const streaming = get().telemetry?.streaming ?? false;
    try {
      await invoke(streaming ? 'stop_stream' : 'start_stream');
      await get().pollTelemetry();
    } catch (err) {
      set({ error: err instanceof Error ? err.message : String(err) });
    }
  },

  pollFrame: async () => {
    try {
      // The app sends raw bytes; the browser preview mock sends a payload with image paths.
      const frame = await invoke<ArrayBuffer | Uint8Array | number[] | FramePayload | null>(
        'get_latest_frame',
      );
      if (!frame) return;
      if (frame instanceof ArrayBuffer || frame instanceof Uint8Array || Array.isArray(frame)) {
        const packet = decodeFramePacket(frame);
        if (!packet) return;
        const gradedFrameUrl = URL.createObjectURL(packet.graded);
        const ungradedFrameUrl = packet.ungraded ? URL.createObjectURL(packet.ungraded) : null;
        // Telemetry (fps, sizes) refreshes on its own timer; only the picture and
        // changed camera settings come with each frame.
        set({
          gradedFrameUrl,
          ungradedFrameUrl,
          ...(packet.meta.capabilities ? { capabilities: packet.meta.capabilities } : {}),
        });
        rotateFrameUrls(ungradedFrameUrl ? [gradedFrameUrl, ungradedFrameUrl] : [gradedFrameUrl]);
        return;
      }
      set({
        gradedFrameUrl: frame.gradedDataUrl,
        ungradedFrameUrl: frame.ungradedDataUrl,
        ...(frame.capabilities ? { capabilities: frame.capabilities } : {}),
      });
    } catch {
      // Frame polling errors are surfaced via telemetry/connection status.
    }
  },

  pollTelemetry: async () => {
    try {
      const telemetry = await invoke<PipelineTelemetry>('get_telemetry');
      const prevError = get().telemetry?.streamError ?? null;
      const newError =
        telemetry.streamError && telemetry.streamError !== prevError ? telemetry.streamError : null;
      set({
        telemetry,
        systemConfig: telemetry.systemConfig,
        activeLutSummary: telemetry.activeLut,
        ...(newError ? { error: newError } : {}),
      });
    } catch {
      // Ignore transient IPC shutdown errors.
    }
  },

  setCameraProperty: async (property, rawValue) => {
    if (property === 'shutter_speed' && rawValue === -1) {
      await get().setShutterRuleAuto(true);
      return;
    }
    try {
      const capabilities = await invoke<CameraCapabilities>('set_camera_property', {
        property,
        rawValue,
      });
      set({
        capabilities,
        error: null,
        ...(property === 'shutter_speed' ? { shutterRuleAuto: false } : {}),
        ...(property === 'focus_area' && rawValue === 14 ? { focusReticle: null } : {}),
      });
    } catch (err) {
      set({ error: err instanceof Error ? err.message : String(err) });
    }
  },

  setShutterRuleAuto: async (enabled) => {
    set({ shutterRuleAuto: enabled });
    if (!enabled) return;
    const targetRaw = findShutterForFps(get().capabilities, get().systemConfig.fpsCap);
    if (targetRaw === null) return;
    try {
      const capabilities = await invoke<CameraCapabilities>('set_camera_property', {
        property: 'shutter_speed',
        rawValue: targetRaw,
      });
      set({ capabilities, error: null });
    } catch (err) {
      set({ error: err instanceof Error ? err.message : String(err) });
    }
  },

  triggerAutofocus: async (x, y, reticleX, reticleY) => {
    const rx = reticleX ?? x;
    const ry = reticleY ?? y;
    if (rx !== undefined && ry !== undefined) {
      set({ focusReticle: { x: rx, y: ry, key: Date.now() } });
    } else {
      set({ focusReticle: null });
    }
    try {
      const capabilities = await invoke<CameraCapabilities | null>('trigger_autofocus', {
        x: x ?? null,
        y: y ?? null,
      });
      if (capabilities) {
        set({ capabilities });
      }
    } catch (err) {
      set({ error: err instanceof Error ? err.message : String(err) });
    }
  },

  resetToWholeAreaAf: async () => {
    await get().triggerAutofocus();
  },

  driveFocus: async (step) => {
    try {
      await invoke('drive_focus', { step });
    } catch (err) {
      set({ error: err instanceof Error ? err.message : String(err) });
    }
  },

  updateLutConfig: async (patch) => {
    const prev = get().lutConfig;
    const next: LutUiConfig = { ...prev, ...patch };
    const lutChanged =
      next.presetOrCube !== prev.presetOrCube || next.isCustomCube !== prev.isCustomCube;
    set({ lutConfig: next, error: null });
    try {
      if (lutChanged) {
        const activeLutSummary = await invoke<LutSummary>('set_lut_config', {
          presetOrCube: next.presetOrCube,
          isCustomCube: next.isCustomCube,
          intensity: next.intensity,
          mirror: next.mirror,
          flip: next.flip,
          crop: next.crop,
        });
        set({ activeLutSummary });
      } else {
        // Sliders and toggles: skip re-sending and re-parsing the whole LUT.
        await invoke('set_lut_settings', {
          intensity: next.intensity,
          mirror: next.mirror,
          flip: next.flip,
          crop: next.crop,
        });
      }
      saveSettings(next, get().systemConfig, lutChanged);
    } catch (err) {
      // A LUT that failed to load must not stay selected (or get saved), since the
      // app is still using the previous one.
      const keepPrevLut = {
        presetOrCube: prev.presetOrCube,
        isCustomCube: prev.isCustomCube,
        customLabel: prev.customLabel,
      };
      set({
        error: err instanceof Error ? err.message : String(err),
        ...(lutChanged ? { lutConfig: { ...get().lutConfig, ...keepPrevLut } } : {}),
      });
    }
  },

  loadCustomCube: async (cubeText, fileName) => {
    await get().updateLutConfig({
      presetOrCube: cubeText,
      isCustomCube: true,
      customLabel: fileName,
    });
  },

  updateSystemConfig: async (patch) => {
    const next = { ...get().systemConfig, ...patch };
    set({ systemConfig: next });
    try {
      const saved = await invoke<SystemConfig>('set_system_config', {
        resolution: next.resolution,
        fpsCap: next.fpsCap,
        autoSleepSensor: next.autoSleepSensor,
      });
      set({ systemConfig: saved });
      saveSettings(get().lutConfig, saved);
      if (patch.fpsCap !== undefined && get().shutterRuleAuto) {
        const targetRaw = findShutterForFps(get().capabilities, saved.fpsCap);
        if (targetRaw !== null) {
          const capabilities = await invoke<CameraCapabilities>('set_camera_property', {
            property: 'shutter_speed',
            rawValue: targetRaw,
          });
          set({ capabilities });
        }
      }
      await get().pollTelemetry();
    } catch (err) {
      set({ error: err instanceof Error ? err.message : String(err) });
    }
  },

  restoreSavedSettings: async () => {
    const saved = await loadSettings().catch(() => null);
    if (!saved) return;
    try {
      const system = await invoke<SystemConfig>('set_system_config', {
        resolution: saved.system.resolution,
        fpsCap: saved.system.fpsCap,
        autoSleepSensor: saved.system.autoSleepSensor,
      });
      const activeLutSummary = await invoke<LutSummary>('set_lut_config', {
        presetOrCube: saved.lut.presetOrCube,
        isCustomCube: saved.lut.isCustomCube,
        intensity: saved.lut.intensity,
        mirror: saved.lut.mirror,
        flip: saved.lut.flip,
        crop: saved.lut.crop,
      });
      set({ systemConfig: system, lutConfig: saved.lut, activeLutSummary });
    } catch {
      // A saved custom LUT that no longer parses: start from the defaults instead.
    }
  },

  setHdmiInput: async (deviceId) => {
    try {
      await invoke('set_hdmi_input', { deviceId: deviceId || null });
      await get().pollTelemetry();
    } catch (err) {
      set({ error: err instanceof Error ? err.message : String(err) });
    }
  },
}));
