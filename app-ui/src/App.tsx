import React, { useCallback, useEffect, useRef, useState } from 'react';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { invoke } from '@tauri-apps/api/core';
import { Check, X } from 'lucide-react';
import { ContextMenuHost, type ContextMenuItem } from './components/ContextMenu';
import { LiveViewport } from './components/LiveViewport';
import { RightInspector } from './components/RightInspector';
import { TopBar } from './components/TopBar';
import { UpdateNotice } from './components/UpdateNotice';
import type { UpdateFeedStatus } from './components/UpdateSettingsCard';
import { useStreamStore } from './state/useStreamStore';
import { WhatsNewNotice } from './components/WhatsNewNotice';

export const App: React.FC = () => {
  const refreshCameras = useStreamStore((s) => s.refreshCameras);
  const pollFrame = useStreamStore((s) => s.pollFrame);
  const pollTelemetry = useStreamStore((s) => s.pollTelemetry);
  const telemetry = useStreamStore((s) => s.telemetry);
  const capabilities = useStreamStore((s) => s.capabilities);
  const streaming = telemetry?.streaming ?? false;
  const connected = telemetry?.connected ?? false;
  const fpsCap = useStreamStore((s) => s.systemConfig.fpsCap);
  const showThirdsGrid = useStreamStore((s) => s.showThirdsGrid);
  const splitEnabled = useStreamStore((s) => s.splitEnabled);
  const lutConfig = useStreamStore((s) => s.lutConfig);
  const focusReticle = useStreamStore((s) => s.focusReticle);
  const cleanOutputMode = useStreamStore((s) => s.cleanOutputMode);
  const inspectorTab = useStreamStore((s) => s.activeTab);
  const error = useStreamStore((s) => s.error);

  const clearError = useStreamStore((s) => s.clearError);
  const toggleStream = useStreamStore((s) => s.toggleStream);
  const triggerAutofocus = useStreamStore((s) => s.triggerAutofocus);
  const resetToWholeAreaAf = useStreamStore((s) => s.resetToWholeAreaAf);
  const setShowThirdsGrid = useStreamStore((s) => s.setShowThirdsGrid);
  const setSplitEnabled = useStreamStore((s) => s.setSplitEnabled);
  const updateLutConfig = useStreamStore((s) => s.updateLutConfig);
  const setCleanOutputMode = useStreamStore((s) => s.setCleanOutputMode);

  const [isEdgeToEdge, setIsEdgeToEdge] = useState(false);

  const restoreSavedSettings = useStreamStore((s) => s.restoreSavedSettings);

  useEffect(() => {
    void restoreSavedSettings().finally(() => {
      void refreshCameras();
      void pollTelemetry();
    });
  }, [restoreSavedSettings, refreshCameras, pollTelemetry]);

  useEffect(() => {
    let mounted = true;
    const syncFrame = async () => {
      try {
        const w = getCurrentWindow();
        const [full, max] = await Promise.all([
          w.isFullscreen ? w.isFullscreen() : Promise.resolve(false),
          w.isMaximized ? w.isMaximized() : Promise.resolve(false),
        ]);
        if (mounted) {
          setIsEdgeToEdge(Boolean(full || max));
        }
      } catch {
        // Browser preview fallback
      }
    };
    void syncFrame();
    window.addEventListener('resize', syncFrame);

    const onKeyDown = (e: KeyboardEvent) => {
      // F11 on Windows; Control-Command-F is the Mac full-screen shortcut.
      const macFullscreen = e.metaKey && e.ctrlKey && e.key.toLowerCase() === 'f';
      if (e.key === 'F11' || macFullscreen) {
        e.preventDefault();
        void (async () => {
          try {
            const w = getCurrentWindow();
            const full = await w.isFullscreen();
            await w.setFullscreen(!full);
            if (mounted) {
              const max = w.isMaximized ? await w.isMaximized() : false;
              setIsEdgeToEdge(Boolean(!full || max));
            }
          } catch {
            // Browser preview fallback
          }
        })();
      }
    };
    window.addEventListener('keydown', onKeyDown);

    return () => {
      mounted = false;
      window.removeEventListener('resize', syncFrame);
      window.removeEventListener('keydown', onKeyDown);
    };
  }, []);

  useEffect(() => {
    if (!cleanOutputMode) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        setCleanOutputMode(false);
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [cleanOutputMode, setCleanOutputMode]);

  // Command+comma on a Mac, Ctrl+comma on Windows: opens the System tab, where the settings are.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== ',' || e.repeat || e.altKey || e.shiftKey || !(e.metaKey || e.ctrlKey)) return;
      e.preventDefault();
      const store = useStreamStore.getState();
      store.setCleanOutputMode(false);
      store.setActiveTab('system');
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, []);

  useEffect(() => {
    if (!streaming) return;
    let active = true;
    let inflight = false;

    const frameIntervalMs = Math.max(16, Math.round(1000 / Math.max(fpsCap, 15)));
    // Nothing to draw while the window is minimized or hidden; OBS and Zoom keep getting
    // frames from the app's own frame thread.
    const hidden = () => document.visibilityState === 'hidden';
    const frameTimer = window.setInterval(() => {
      if (!active || inflight || hidden()) return;
      inflight = true;
      void pollFrame().finally(() => {
        inflight = false;
      });
    }, frameIntervalMs);

    const telemetryTimer = window.setInterval(() => {
      if (active && !hidden()) void pollTelemetry();
    }, 500);

    return () => {
      active = false;
      window.clearInterval(frameTimer);
      window.clearInterval(telemetryTimer);
    };
  }, [streaming, fpsCap, pollFrame, pollTelemetry]);

  // A check mark for the on/off items; the others keep the same indent.
  const checkIcon = (on: boolean) =>
    on ? <Check size={14} /> : <span style={{ width: 14, display: 'inline-block' }} />;

  const contextItems: ContextMenuItem[] = [
    ...(connected
      ? [
          {
            label: streaming ? 'Stop Live View' : 'Start Live View',
            run: () => void toggleStream(),
          },
          {
            label: 'Trigger Autofocus',
            run: () => void triggerAutofocus(),
          },
          ...(focusReticle !== null || capabilities?.properties.focus_area?.current.raw === 1
            ? [
                {
                  label: 'Reset to Whole Area AF',
                  run: () => void resetToWholeAreaAf(),
                },
              ]
            : []),
        ]
      : []),
    {
      label: 'Rule-of-Thirds Grid',
      icon: checkIcon(showThirdsGrid),
      run: () => setShowThirdsGrid(!showThirdsGrid),
    },
    {
      label: 'LUT Split Wipe',
      icon: checkIcon(splitEnabled),
      run: () => void setSplitEnabled(!splitEnabled),
    },
    {
      label: 'Mirror Horizontal',
      icon: checkIcon(lutConfig.mirror),
      run: () => void updateLutConfig({ mirror: !lutConfig.mirror }),
    },
    {
      label: 'Reset LUT to Neutral',
      run: () =>
        void updateLutConfig({
          presetOrCube: 'neutral',
          isCustomCube: false,
          customLabel: null,
          intensity: 1.0,
        }),
    },
    {
      label: cleanOutputMode ? 'Exit Clean Output Mode' : 'Clean Output Mode',
      icon: checkIcon(cleanOutputMode),
      run: () => setCleanOutputMode(!cleanOutputMode),
    },
    {
      label: 'Toggle Fullscreen',
      run: () => {
        void (async () => {
          try {
            const w = getCurrentWindow();
            const full = await w.isFullscreen();
            await w.setFullscreen(!full);
          } catch {
            // Browser preview fallback
          }
        })();
      },
    },
    {
      label: 'Refresh USB Cameras',
      run: () => void refreshCameras(),
    },
  ];

  // The shared menu reads the latest items through a ref, so it isn't re-attached every render.
  const itemsRef = useRef(contextItems);
  itemsRef.current = contextItems;
  const appItems = useCallback(() => itemsRef.current, []);

  return (
    <div
      className={`app-window-frame${cleanOutputMode ? ' is-clean-output' : ''}${isEdgeToEdge || cleanOutputMode ? ' native-titlebar' : ''}`}
    >
      {!cleanOutputMode && <TopBar />}
      {!cleanOutputMode && error && (
        <div role="alert" className="error-banner">
          <span>{error}</span>
          <button
            type="button"
            className="icon-button"
            aria-label="Dismiss error"
            onClick={clearError}
          >
            <X size={14} />
          </button>
        </div>
      )}
      <main className="studio-body">
        <LiveViewport />
        {!cleanOutputMode && <RightInspector />}
      </main>
      <ContextMenuHost appItems={appItems} />
      <WhatsNewNotice appName="TruongStream" />
      <UpdateNotice
        appName="TruongStream"
        hidden={cleanOutputMode || inspectorTab === 'system'}
        check={async () => {
          const feed = await invoke<UpdateFeedStatus>('check_update_feed');
          return feed.available ? feed.version : null;
        }}
        onView={() => useStreamStore.getState().setActiveTab('system')}
      />
    </div>
  );
};

export default App;
