import React, { useEffect, useState } from 'react';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { X } from 'lucide-react';
import { ContextMenu, type ContextMenuItem } from './components/ContextMenu';
import { LiveViewport } from './components/LiveViewport';
import { RightInspector } from './components/RightInspector';
import { TopBar } from './components/TopBar';
import { UpdateNotice } from './components/UpdateNotice';
import { availableUpdate, checkForUpdate } from './services/updates';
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

  const [contextMenu, setContextMenu] = useState<{ x: number; y: number } | null>(null);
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

  const contextItems: ContextMenuItem[] = [
    ...(connected
      ? [
          {
            id: 'stream',
            label: streaming ? 'Stop Live View' : 'Start Live View',
            onSelect: () => void toggleStream(),
          },
          {
            id: 'af',
            label: 'Trigger Autofocus',
            onSelect: () => void triggerAutofocus(),
          },
          ...(focusReticle !== null || capabilities?.properties.focus_area?.current.raw === 1
            ? [
                {
                  id: 'whole-area-af',
                  label: 'Reset to Whole Area AF',
                  onSelect: () => void resetToWholeAreaAf(),
                },
              ]
            : []),
        ]
      : []),
    {
      id: 'thirds',
      label: 'Rule-of-Thirds Grid',
      checked: showThirdsGrid,
      dividerBefore: connected,
      onSelect: () => setShowThirdsGrid(!showThirdsGrid),
    },
    {
      id: 'split',
      label: 'LUT Split Wipe',
      checked: splitEnabled,
      onSelect: () => void setSplitEnabled(!splitEnabled),
    },
    {
      id: 'mirror',
      label: 'Mirror Horizontal',
      checked: lutConfig.mirror,
      onSelect: () => void updateLutConfig({ mirror: !lutConfig.mirror }),
    },
    {
      id: 'reset-lut',
      label: 'Reset LUT to Neutral',
      onSelect: () =>
        void updateLutConfig({
          presetOrCube: 'neutral',
          isCustomCube: false,
          customLabel: null,
          intensity: 1.0,
        }),
    },
    {
      id: 'clean-output',
      label: cleanOutputMode ? 'Exit Clean Output Mode' : 'Clean Output Mode',
      checked: cleanOutputMode,
      dividerBefore: true,
      onSelect: () => setCleanOutputMode(!cleanOutputMode),
    },
    {
      id: 'fullscreen',
      label: 'Toggle Fullscreen',
      onSelect: () => {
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
      id: 'refresh-cameras',
      label: 'Refresh USB Cameras',
      dividerBefore: true,
      onSelect: () => void refreshCameras(),
    },
  ];

  return (
    <div
      className={`app-window-frame${cleanOutputMode ? ' is-clean-output' : ''}${isEdgeToEdge || cleanOutputMode ? ' native-titlebar' : ''}`}
      onContextMenu={(e) => {
        e.preventDefault();
        setContextMenu({ x: e.clientX, y: e.clientY });
      }}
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
      {contextMenu && (
        <ContextMenu
          x={contextMenu.x}
          y={contextMenu.y}
          items={contextItems}
          onClose={() => setContextMenu(null)}
        />
      )}
      <WhatsNewNotice appName="TruongStream" />
      <UpdateNotice
        appName="TruongStream"
        hidden={cleanOutputMode || inspectorTab === 'system'}
        // Leave a found update alone: re-checking could swap it out during an install.
        check={async () => (availableUpdate() ?? (await checkForUpdate()))?.version ?? null}
        onView={() => useStreamStore.getState().setActiveTab('system')}
      />
    </div>
  );
};

export default App;
