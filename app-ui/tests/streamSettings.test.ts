// @vitest-environment jsdom
import { beforeEach, describe, expect, it, vi } from 'vitest';

const { calls, folder } = vi.hoisted(() => ({
  calls: [] as { cmd: string; args: Record<string, unknown> | undefined }[],
  folder: { settings: {} as Record<string, unknown>, cube: null as string | null },
}));

vi.mock('@tauri-apps/api/core', () => ({
  invoke: async (cmd: string, args?: Record<string, unknown>) => {
    calls.push({ cmd, args });
    switch (cmd) {
      case 'settings_all':
        return { ...folder.settings };
      case 'settings_set':
        folder.settings[args!.key as string] = args!.value;
        return null;
      case 'load_custom_lut':
        return folder.cube;
      case 'save_custom_lut':
        folder.cube = args!.cube as string;
        return null;
      case 'set_system_config':
        return args ?? null;
      case 'set_lut_config':
        return {
          title: 'LUT',
          size: 33,
          domain_min: [0, 0, 0],
          domain_max: [1, 1, 1],
          texel_count: 1,
        };
      default:
        return null;
    }
  },
}));

import { importLocalStorage, loadAppSettings } from '../src/lib/appSettings';
import { useStreamStore } from '../src/state/useStreamStore';

const LEGACY = {
  lut: {
    presetOrCube: '',
    isCustomCube: true,
    customLabel: 'film.cube',
    intensity: 0.6,
    mirror: true,
    flip: false,
    crop: 1,
  },
  system: { resolution: '1080p', fpsCap: 60, autoSleepSensor: false },
};

async function startApp() {
  await loadAppSettings();
  importLocalStorage({ 'truongstream.settings.v1': 'stream.settings' });
  await useStreamStore.getState().restoreSavedSettings();
}

describe('saved settings', () => {
  beforeEach(() => {
    (window as unknown as { __TAURI_INTERNALS__: object }).__TAURI_INTERNALS__ = {};
    calls.length = 0;
    folder.settings = {};
    folder.cube = null;
    localStorage.clear();
  });

  it('moves the look, output and custom LUT out of the web view storage once', async () => {
    localStorage.setItem('truongstream.settings.v1', JSON.stringify(LEGACY));
    localStorage.setItem('truongstream.customCube.v1', 'LUT_3D_SIZE 2');

    await startApp();
    await new Promise((resolve) => setTimeout(resolve, 300));

    expect(folder.settings['stream.settings']).toMatchObject({ system: { fpsCap: 60 } });
    expect(folder.cube).toBe('LUT_3D_SIZE 2');
    expect(useStreamStore.getState().lutConfig).toMatchObject({
      intensity: 0.6,
      mirror: true,
      presetOrCube: 'LUT_3D_SIZE 2',
    });
    // The old copy is left alone, so an older build still finds it.
    expect(localStorage.getItem('truongstream.settings.v1')).not.toBeNull();

    // The next start reads the folder and doesn't move anything again.
    calls.length = 0;
    await startApp();
    expect(calls.some((c) => c.cmd === 'save_custom_lut')).toBe(false);
    expect(useStreamStore.getState().lutConfig.presetOrCube).toBe('LUT_3D_SIZE 2');
  });

  it('saves a slider move once, after the drag', async () => {
    await startApp();
    calls.length = 0;
    const store = useStreamStore.getState();
    await store.updateLutConfig({ intensity: 0.3 });
    await store.updateLutConfig({ intensity: 0.4 });
    await store.updateLutConfig({ intensity: 0.5 });
    await new Promise((resolve) => setTimeout(resolve, 300));
    const saves = calls.filter((c) => c.cmd === 'settings_set');
    expect(saves).toHaveLength(1);
    expect(folder.settings['stream.settings']).toMatchObject({ lut: { intensity: 0.5 } });
  });
});
