'use client';

import { useEffect } from 'react';
import { apiUrl } from '../lib/api';

export function ErrorReporter() {
  useEffect(() => {
    const send = (message: string, stack?: string) => {
      fetch(apiUrl('/api/client-errors'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          message: message.slice(0, 1900),
          stack,
          url: typeof window !== 'undefined' ? window.location.href : undefined,
          userAgent: typeof navigator !== 'undefined' ? navigator.userAgent : undefined,
        }),
      }).catch(() => { /* never surface reporting failures */ });
    };

    const onError = (event: ErrorEvent) => {
      send(event.message || 'window error', event.error?.stack);
    };
    const onRejection = (event: PromiseRejectionEvent) => {
      const reason = event.reason;
      send(`unhandled rejection: ${String(reason)}`, reason?.stack);
    };

    window.addEventListener('error', onError);
    window.addEventListener('unhandledrejection', onRejection);
    return () => {
      window.removeEventListener('error', onError);
      window.removeEventListener('unhandledrejection', onRejection);
    };
  }, []);

  return null;
}
