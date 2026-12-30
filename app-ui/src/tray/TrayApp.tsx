import React, { useCallback, useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { Check, Copy, Pause, Play } from 'lucide-react';
import { MiniActions, MiniRow, MiniView, useMiniViewVisibility, type MiniTone } from './MiniView';

interface TrayStatusInfo {
  /** The connected camera's name. */
  camera: string | null;
  /** How many apps use the camera or the feed. */
  viewers: number;
  connected: boolean;
  streaming: boolean;
  sleeping: boolean;
  fps: number;
  lut: string;
  stream_url: string;
  stream_error: string | null;
}

const isTauri = (): boolean => typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window;
const message = (err: unknown) => (err instanceof Error ? err.message : String(err));

/** How often the mini view re-reads the camera while it is open. Nothing runs while it is hidden. */
const REFRESH_MS = 2000;

export const TrayApp: React.FC = () => {
  const [info, setInfo] = useState<TrayStatusInfo | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [copied, setCopied] = useState(false);
  const timer = useRef<number | null>(null);

  const refresh = useCallback(async () => {
    if (!isTauri()) return;
    try {
      setInfo(await invoke<TrayStatusInfo>('get_tray_status'));
    } catch (err) {
      setError(message(err));
    }
  }, []);

  const stop = useCallback(() => {
    if (timer.current !== null) window.clearInterval(timer.current);
    timer.current = null;
  }, []);

  useMiniViewVisibility(() => {
    void refresh();
    if (timer.current === null)
      timer.current = window.setInterval(() => void refresh(), REFRESH_MS);
  }, stop);

  useEffect(() => {
    if (!copied) return;
    const id = window.setTimeout(() => setCopied(false), 1500);
    return () => window.clearTimeout(id);
  }, [copied]);

  const run = async (command: string) => {
    setBusy(true);
    try {
      await invoke(command);
      setError(null);
      await refresh();
    } catch (err) {
      setError(message(err));
    } finally {
      setBusy(false);
    }
  };

  let status: { label: string; tone: MiniTone } = { label: 'No camera', tone: 'muted' };
  if (info?.sleeping) status = { label: 'Sleeping', tone: 'warn' };
  else if (info?.streaming) status = { label: 'Live', tone: 'ok' };
  else if (info?.connected) status = { label: 'Connected', tone: 'info' };
  else if (info?.stream_error) status = { label: 'Stopped', tone: 'danger' };

  const live = Boolean(info?.streaming || info?.sleeping);

  return (
    <MiniView
      name="TruongStream"
      icon="/app-icon.png"
      status={status}
      error={error ?? info?.stream_error ?? null}
      onOpen={() => invoke('show_main_window')}
      onQuit={() => invoke('request_quit')}
      actions={
        <MiniActions>
          <button
            type="button"
            className="button"
            disabled={busy || !info?.connected}
            onClick={() => void run(live ? 'stop_stream' : 'start_stream')}
          >
            {live ? <Pause size={13} /> : <Play size={13} />}
            <span>{live ? 'Stop Live View' : 'Start Live View'}</span>
          </button>
          <button
            type="button"
            className="button"
            disabled={!info}
            onClick={() => {
              if (!info) return;
              void navigator.clipboard.writeText(info.stream_url).then(
                () => setCopied(true),
                (err) => setError(message(err)),
              );
            }}
          >
            {copied ? <Check size={13} /> : <Copy size={13} />}
            <span>{copied ? 'Copied' : 'Copy Feed URL'}</span>
          </button>
        </MiniActions>
      }
    >
      <MiniRow label="Camera">{info?.camera ?? 'No camera'}</MiniRow>
      <MiniRow label="In use by">
        {info?.viewers ? `${info.viewers} ${info.viewers === 1 ? 'app' : 'apps'}` : 'Nothing'}
      </MiniRow>
      <MiniRow label="Frame rate">
        {info?.streaming && !info.sleeping ? `${info.fps.toFixed(1)} fps` : '—'}
      </MiniRow>
      <MiniRow label="Look">{info?.lut || 'None'}</MiniRow>
      <MiniRow label="Feed">{info?.stream_url ?? 'Starting'}</MiniRow>
    </MiniView>
  );
};
