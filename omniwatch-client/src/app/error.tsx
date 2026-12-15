"use client";

import { useEffect } from 'react';
import { AlertTriangle } from 'lucide-react';
import { apiUrl } from '../lib/api';

export default function Error({ error, reset }: { error: Error & { digest?: string }; reset: () => void }) {
  useEffect(() => {
    const payload = {
      message: error.message || 'unknown client error',
      stack: error.stack,
      componentStack: error.digest ? `digest:${error.digest}` : undefined,
      url: typeof window !== 'undefined' ? window.location.href : undefined,
      userAgent: typeof navigator !== 'undefined' ? navigator.userAgent : undefined,
    };
    fetch(apiUrl('/api/client-errors'), {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload),
    }).catch(() => { /* reporting must never make things worse */ });
  }, [error]);

  return (
    <div style={{ width: '100vw', height: '100vh', background: '#000', color: '#fff', display: 'flex', flexDirection: 'column', alignItems: 'center', justifyContent: 'center', fontFamily: 'monospace', padding: '24px', textAlign: 'center' }}>
      <AlertTriangle size={64} color="#ef4444" style={{ marginBottom: '20px' }} />
      <h1 style={{ fontSize: '24px', letterSpacing: '2px', color: '#ef4444' }}>SYSTEM FAILURE</h1>
      <p style={{ color: '#888', marginTop: '10px', maxWidth: '640px' }}>{error.message || 'The OmniWatch visualizer encountered a critical runtime failure.'}</p>
      <p style={{ color: '#444', fontSize: '11px', marginTop: '12px' }}>
        This error was reported to the server (see /api/client-errors). Reload the page to continue.
        {' '}Build {process.env.NEXT_PUBLIC_BUILD_TIME ? new Date(process.env.NEXT_PUBLIC_BUILD_TIME).toLocaleString() : 'dev'}.
      </p>
      {error.stack && (
        <details style={{ marginTop: '12px', maxWidth: '720px', color: '#555', fontSize: '11px', textAlign: 'left' }}>
          <summary style={{ cursor: 'pointer', color: '#777' }}>Details</summary>
          <pre style={{ whiteSpace: 'pre-wrap', wordBreak: 'break-word' }}>{error.stack}</pre>
        </details>
      )}
      <button onClick={() => reset()} style={{ marginTop: '20px', padding: '10px 20px', background: '#ef4444', color: '#fff', border: 'none', borderRadius: '4px', cursor: 'pointer', fontWeight: 'bold' }}>
        REBOOT SYSTEM
      </button>
    </div>
  );
}
