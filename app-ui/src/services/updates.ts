// Signed updates run in Rust (`check_update_feed`, `install_native_update`): the window holds no
// updater or process plugin permission.
import { getVersion } from '@tauri-apps/api/app';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';

export interface AvailableUpdate {
  version: string;
  currentVersion: string;
  date: string | null;
  notes: string | null;
}

interface UpdateProgress {
  downloaded: number;
  total: number | null;
}

let pending: AvailableUpdate | null = null;
const listeners = new Set<(u: AvailableUpdate | null) => void>();

export const appVersion = () => getVersion();

export function availableUpdate(): AvailableUpdate | null {
  return pending;
}

export function onUpdateChange(fn: (u: AvailableUpdate | null) => void): () => void {
  listeners.add(fn);
  return () => {
    listeners.delete(fn);
  };
}

const toError = (e: unknown) => (e instanceof Error ? e : new Error(String(e)));
const checkFeed = () => invoke<AvailableUpdate | null>('check_update_feed');

async function checkWithDiagnosis(): Promise<AvailableUpdate | null> {
  try {
    return await checkFeed();
  } catch (first) {
    await new Promise((r) => setTimeout(r, 1500));
    try {
      return await checkFeed();
    } catch (e) {
      const status = await invoke<string>('update_feed_status').catch(() => '');
      if (status === 'feed_not_found') {
        throw new Error(
          'No update feed is available yet. In-app updates start when a release is published.',
        );
      }
      if (status && status !== 'ok') {
        throw new Error(`${status}. Try again in a few minutes.`);
      }
      throw toError(e ?? first);
    }
  }
}

export async function checkForUpdate(): Promise<AvailableUpdate | null> {
  pending = (await checkWithDiagnosis()) ?? null;
  listeners.forEach((fn) => fn(pending));
  return pending;
}

export async function installUpdate(
  onProgress: (downloaded: number, total: number | null) => void,
): Promise<void> {
  if (!pending) throw new Error('No update available');
  const stop = await listen<UpdateProgress>('desktop-update-progress', (event) =>
    onProgress(event.payload.downloaded, event.payload.total ?? null),
  ).catch(() => undefined);
  try {
    // Rust downloads and verifies first, then closes the camera session, installs and restarts.
    await invoke('install_native_update');
  } catch (e) {
    throw toError(e);
  } finally {
    stop?.();
  }
}
