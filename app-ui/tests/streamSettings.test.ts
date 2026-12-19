// @vitest-environment jsdom
import { beforeEach, describe, expect, it, vi } from 'vitest';

const { calls, folder } = vi.hoisted(() => ({
  calls: [] as { cmd: string; args: unknown }[],
  folder: { value: null as unknown },
}));

vi.mock('@tauri-apps/api/core', () => ({
  invoke: async (cmd: string, args?: Record<string, unknown>) => {
    calls.push({ cmd, args });
    switch (cmd) {
      case 'load_stream_settings':
        return folder.value;
      case 'save_stream_settings':
        folder.value = { ...(args?.settings as object), cube: args?.cube ?? undefined };
        return null;
      case 'set_system_config':
        return (args as { resolution: string; fpsCap: number; autoSleepSensor: boolean }) ?? null;
      case 'set_lut_config':
        return { title: 'LUT', size: 33, domain_min: [0, 0, 0], domain_max: [1, 1, 1], texel_count: 1 };
      default:
        return null;
    }
  },
}));

import { useStreamStore } from '../src/state/useStreamStore';

const LEGACY = {
  lut: { presetOrCube: '', isCustomCube: true, customLabel: 'film.cube', intensity: 0.6, mirror: true, flip: false, crop: 1 },
  system: { resolution: '1080p', fpsCap: 60, autoSleepSensor: false },
};

describe('saved settings', () => {
  beforeEach(() => {
    calls.length = 0;
    folder.value = null;
    localStorage.clear();
  });

  it('moves settings out of the web view storage once and keeps the old copy', async () => {
    localStorage.setItem('truongstream.settings.v1', JSON.stringify(LEGACY));
    localStorage.setItem('truongstream.customCube.v1', 'LUT_3D_SIZE 2');

    await useStreamStore.getState().restoreSavedSettings();

    const saves = calls.filter((c) => c.cmd === 'save_stream_settings');
    expect(saves).toHaveLength(1);
    expect(saves[0].args).toMatchObject({ cube: 'LUT_3D_SIZE 2', settings: { system: { fpsCap: 60 } } });
    expect(useStreamStore.getState().lutConfig).toMatchObject({ intensity: 0.6, mirror: true, presetOrCube: 'LUT_3D_SIZE 2' });
    expect(localStorage.getItem('truongstream.settings.v1')).not.toBeNull();
    expect(Number(localStorage.getItem('truongstream.settings.movedAt'))).toBeGreaterThan(0);

    // The next start reads the folder and doesn't move anything again.
    calls.length = 0;
    await useStreamStore.getState().restoreSavedSettings();
    expect(calls.some((c) => c.cmd === 'save_stream_settings')).toBe(false);
    expect(useStreamStore.getState().lutConfig.presetOrCube).toBe('LUT_3D_SIZE 2');
  });

  it('removes the old copy 30 days after the move', async () => {
    folder.value = { ...LEGACY, cube: 'LUT_3D_SIZE 2' };
    localStorage.setItem('truongstream.settings.v1', JSON.stringify(LEGACY));
    localStorage.setItem('truongstream.settings.movedAt', String(Date.now() - 31 * 24 * 60 * 60 * 1000));

    await useStreamStore.getState().restoreSavedSettings();

    expect(localStorage.getItem('truongstream.settings.v1')).toBeNull();
    expect(localStorage.getItem('truongstream.settings.movedAt')).toBeNull();
  });
});
