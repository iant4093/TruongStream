import './theme/themes';
import React from 'react';
import ReactDOM from 'react-dom/client';
import { installBrowserPreviewMocksIfNeeded } from './dev/mockTauri';
import App from './App';
import { ErrorBoundary } from './components/ErrorBoundary';
import './styles/tokens.css';
import './styles/motion.css';
import { installMotion } from './lib/motion';
import { installAppShell } from './lib/appShell';
import { loadAppSettings, importLocalStorage } from './lib/appSettings';
import './blockPrint';

installMotion();
installAppShell({ appName: 'TruongStream', main: true });

installBrowserPreviewMocksIfNeeded();

// Keep the web view's own right-click menu (Reload, Back, Print) out of the app.
// Text boxes keep theirs for copy and paste.
document.addEventListener('contextmenu', (event) => {
  const target = event.target instanceof Element ? event.target : null;
  if (target?.closest('input, textarea, [contenteditable="true"]')) return;
  event.preventDefault();
});

async function start() {
  // settings.json, read once before the first paint. The look and output choices come over
  // once from the web view's storage, where versions before 1.0.69 kept them.
  await loadAppSettings();
  importLocalStorage({ 'truongstream.settings.v1': 'stream.settings' });
  ReactDOM.createRoot(document.getElementById('root') as HTMLElement).render(
    <React.StrictMode>
      <ErrorBoundary>
        <App />
      </ErrorBoundary>
    </React.StrictMode>,
  );
}

void start();
