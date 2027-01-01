'use client';

import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { AlertTriangle } from 'lucide-react';
import { fetchEvents, fetchHealth, fetchLiveTracks, apiSourceLink, streamUrl } from '../lib/api';
import { LAYER_DEFS } from '../lib/layers';
import type { VisualMode } from '../lib/layers';
import type { HealthResponse, LiveClassStatus, LiveTrack, OmniEvent, SourceStatusMap } from '../lib/types';
import { isSignal } from '../lib/types';
import { TopBar, LocateBar } from '../components/TopBar';
import { FiltersBar, type Filters } from '../components/FiltersBar';
import { LayerPanel } from '../components/LayerPanel';
import { StatusPanel } from '../components/StatusPanel';
import { LiveFeed } from '../components/LiveFeed';
import { JarvisChat } from '../components/JarvisChat';
import { Ticker } from '../components/Ticker';
import { MapView } from '../components/MapView';

const LAYER_STORAGE_KEY = 'omniwatch.layers.v2';

function loadLayers(): Set<string> {
  if (typeof window === 'undefined') return new Set(LAYER_DEFS.map(l => l.key));
  try {
    const raw = window.localStorage.getItem(LAYER_STORAGE_KEY);
    if (!raw) return new Set(LAYER_DEFS.map(l => l.key));
    const parsed = JSON.parse(raw);
    if (Array.isArray(parsed)) return new Set(parsed.filter((k: unknown) => typeof k === 'string'));
  } catch { /* fall through to defaults */ }
  return new Set(LAYER_DEFS.map(l => l.key));
}

export default function OmniWatchDashboard() {
  const [events, setEvents] = useState<OmniEvent[]>([]);
  const [sources, setSources] = useState<SourceStatusMap>({});
  const [health, setHealth] = useState<HealthResponse | null>(null);
  const [lastUpdate, setLastUpdate] = useState('');
  const lastUpdateRef = useRef('');
  const [sweepDurationMs, setSweepDurationMs] = useState(0);
  const [refreshIntervalMs, setRefreshIntervalMs] = useState(15 * 60 * 1000);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);

  const [filters, setFilters] = useState<Filters>({ severity: '', timeRange: '', source: '', hideNonLive: true });
  const [enabledLayers, setEnabledLayers] = useState<Set<string>>(() => loadLayers());
  const [layerPanelOpen, setLayerPanelOpen] = useState(true);
  const [statusOpen, setStatusOpen] = useState(false);
  const [mobileLayersOpen, setMobileLayersOpen] = useState(false);

  const [visualMode, setVisualMode] = useState<VisualMode>('standard');
  const [selected, setSelected] = useState<OmniEvent | null>(null);
  const [focusToken, setFocusToken] = useState(0);

  const [searchOpen, setSearchOpen] = useState(false);
  const [searchQuery, setSearchQuery] = useState('');

  const [chatOpen, setChatOpen] = useState(false);

  const [liveTracks, setLiveTracks] = useState<LiveTrack[]>([]);
  const [liveStatus, setLiveStatus] = useState<{ aircraft: LiveClassStatus; vessels: LiveClassStatus } | null>(null);
  const [sseConnected, setSseConnected] = useState(false);
  const [nowMs, setNowMs] = useState<number>(0);

  const loadEvents = useCallback(async () => {
    try {
      const data = await fetchEvents();
      setEvents(data.events || []);
      setSources(data.sources || {});
      setLastUpdate(data.timestamp);
      lastUpdateRef.current = data.timestamp;
      setSweepDurationMs(data.sweepDurationMs || 0);
      if (data.refreshIntervalMs) setRefreshIntervalMs(data.refreshIntervalMs);
      setNowMs(Date.now());
      setError(null);
    } catch (err) {
      setError(`Could not reach the OmniWatch API: ${(err as Error).message}`);
    } finally {
      setLoading(false);
    }
  }, []);

  const loadHealth = useCallback(async () => {
    try {
      setHealth(await fetchHealth());
    } catch { /* health banner handled via events error */ }
  }, []);

  const loadLive = useCallback(async () => {
    try {
      const data = await fetchLiveTracks();
      setLiveTracks(data.tracks || []);
      if (data.status) setLiveStatus(data.status);
    } catch { /* live tracking is optional */ }
  }, []);

  useEffect(() => {
    const initial = setTimeout(() => {
      void loadEvents();
      void loadHealth();
      void loadLive();
    }, 0);
    const eventPoll = setInterval(() => void loadEvents(), 60000);
    const healthPoll = setInterval(() => void loadHealth(), 120000);
    const livePoll = setInterval(() => void loadLive(), 15000);
    const clockTick = setInterval(() => setNowMs(Date.now()), 30000);
    return () => {
      clearTimeout(initial);
      clearInterval(eventPoll);
      clearInterval(healthPoll);
      clearInterval(livePoll);
      clearInterval(clockTick);
    };
  }, [loadEvents, loadHealth, loadLive]);

  useEffect(() => {
    let source: EventSource | null = null;
    let retry: ReturnType<typeof setTimeout> | undefined;
    let sweepTimer: ReturnType<typeof setTimeout> | undefined;
    function connect() {
      source = new EventSource(streamUrl());
      source.onopen = () => setSseConnected(true);
      source.onmessage = event => {
        try {
          const data = JSON.parse(event.data);
          if (data.type === 'connected') setSseConnected(true);
          if (data.type === 'sweep_complete') {
            setSseConnected(true);
            if (typeof data.timestamp === 'string' && data.timestamp === lastUpdateRef.current) {
              return;
            }
            if (sweepTimer) clearTimeout(sweepTimer);
            sweepTimer = setTimeout(() => {
              sweepTimer = undefined;
              void loadEvents();
              void loadHealth();
            }, 250);
          }
        } catch { /* ignore malformed frames */ }
      };
      source.onerror = () => {
        if (source?.readyState === EventSource.CLOSED) {
          setSseConnected(false);
          retry = setTimeout(connect, 5000);
        }
      };
    }
    connect();
    return () => {
      source?.close();
      if (retry) clearTimeout(retry);
      if (sweepTimer) clearTimeout(sweepTimer);
    };
  }, [loadEvents, loadHealth]);

  const persistLayers = useCallback((next: Set<string>) => {
    setEnabledLayers(next);
    try { window.localStorage.setItem(LAYER_STORAGE_KEY, JSON.stringify([...next])); } catch { /* storage unavailable */ }
  }, []);

  const toggleLayer = (key: string) => {
    const next = new Set(enabledLayers);
    if (next.has(key)) next.delete(key);
    else next.add(key);
    persistLayers(next);
  };

  const visibleEvents = useMemo(() => {
    return events.filter(ev => {
      const specific = LAYER_DEFS.find(l => l.sources && l.sources.includes(ev.source) && l.types.includes(ev.eventType));
      if (specific) { if (!enabledLayers.has(specific.key)) return false; }
      else {
        const byType = LAYER_DEFS.find(l => !l.sources && l.types.includes(ev.eventType));
        if (byType && !enabledLayers.has(byType.key)) return false;
      }
      const cls = ev.provenance?.fetchClass;
      if (filters.hideNonLive && cls && cls !== 'live' && cls !== 'delayed') return false;
      if (filters.severity && ev.severity !== filters.severity) return false;
      if (filters.source && ev.source !== filters.source) return false;
      if (filters.timeRange && nowMs > 0) {
        const windows: Record<string, number> = { hour: 3600000, day: 86400000, week: 604800000 };
        const ms = windows[filters.timeRange];
        if (ms && nowMs - new Date(ev.sourceTimestamp || ev.timestamp).getTime() > ms) return false;
      }
      return true;
    });
  }, [events, enabledLayers, filters, nowMs]);

  // Map shows every layer; feed, counts and ticker only show discrete events, so static
  // context (bases, datacenters, cameras), positions and price prints never read as alerts.
  const visibleSignals = useMemo(() => visibleEvents.filter(isSignal), [visibleEvents]);

  const feedEvents = useMemo(() => {
    const sevRank: Record<string, number> = { critical: 3, major: 2, moderate: 1, minor: 0 };
    const sorted = [...visibleSignals].sort((a, b) => {
      const sDiff = (sevRank[b.severity] ?? 0) - (sevRank[a.severity] ?? 0);
      if (sDiff !== 0) return sDiff;
      return new Date(b.sourceTimestamp || b.timestamp).getTime() - new Date(a.sourceTimestamp || a.timestamp).getTime();
    });
    // True round-robin across sources (each source's queue is severity/recency
    // sorted) so no single high-volume feed like DeepState drowns out the rest.
    const queues = new Map<string, OmniEvent[]>();
    for (const ev of sorted) {
      const q = queues.get(ev.source);
      if (q) q.push(ev);
      else queues.set(ev.source, [ev]);
    }
    const lanes = [...queues.values()];
    const out: OmniEvent[] = [];
    for (let round = 0; out.length < 80; round++) {
      let added = false;
      for (const lane of lanes) {
        if (round < lane.length) {
          out.push(lane[round]);
          added = true;
          if (out.length >= 80) break;
        }
      }
      if (!added) break;
    }
    return out;
  }, [visibleSignals]);

  const liveAircraftCount = useMemo(
    () => liveTracks.filter(t => t.type === 'aircraft').length,
    [liveTracks],
  );
  const liveVesselCount = useMemo(
    () => liveTracks.filter(t => t.type === 'vessel').length,
    [liveTracks],
  );

  const criticalCount = visibleSignals.filter(e => e.severity === 'critical').length;
  const majorCount = visibleSignals.filter(e => e.severity === 'major').length;
  const searchResults = searchQuery.trim()
    ? visibleEvents.filter(e => e.title.toLowerCase().includes(searchQuery.toLowerCase()) || e.source.toLowerCase().includes(searchQuery.toLowerCase()))
    : [];

  const stale = Boolean(lastUpdate) && nowMs > 0 && nowMs - new Date(lastUpdate).getTime() > refreshIntervalMs * 2.5;
  const disabledCount = health?.disabledSources ?? 0;
  const errorCount = health?.errorSources ?? 0;
  const sourceHealth = health?.sourceHealth ?? [];

  const selectFromFeed = (event: OmniEvent) => {
    setSelected(event);
    setFocusToken(t => t + 1);
    setSearchOpen(false);
  };

  return (
    <div style={{ position: 'relative', width: '100vw', height: '100vh', background: '#000', overflow: 'hidden' }}>
      <TopBar
        sseConnected={sseConnected}
        signalCount={visibleSignals.length}
        criticalCount={criticalCount}
        majorCount={majorCount}
        liveTracks={liveTracks}
        visualMode={visualMode}
        onVisualMode={setVisualMode}
        onToggleSearch={() => setSearchOpen(o => !o)}
        searchOpen={searchOpen}
        searchQuery={searchQuery}
        onSearchQuery={setSearchQuery}
        chatOpen={chatOpen}
        onToggleChat={() => setChatOpen(o => !o)}
        onToggleMobileLayers={() => setMobileLayersOpen(o => !o)}
      />

      <FiltersBar filters={filters} onChange={patch => setFilters(prev => ({ ...prev, ...patch }))} sources={sources} />

      {searchOpen && (
        <LocateBar
          query={searchQuery}
          onChange={setSearchQuery}
          results={searchResults}
          onSelect={id => {
            const found = visibleEvents.find(e => e.id === id);
            if (found) selectFromFeed(found);
          }}
          onClose={() => { setSearchOpen(false); setSearchQuery(''); }}
        />
      )}

      <div className="ow-left-panel-wrap">
        <LayerPanel
          open={layerPanelOpen}
          onToggle={() => setLayerPanelOpen(o => !o)}
          enabledLayers={enabledLayers}
          onToggleLayer={toggleLayer}
          onAllOn={() => persistLayers(new Set(LAYER_DEFS.map(l => l.key)))}
          onAllOff={() => persistLayers(new Set())}
          events={events}
          liveAircraftCount={liveAircraftCount}
          liveVesselCount={liveVesselCount}
          mobileOpen={mobileLayersOpen}
        />
        <div className="ow-left-panel ow-left-panel-status">
          <StatusPanel
            open={statusOpen}
            onToggle={() => setStatusOpen(o => !o)}
            health={sourceHealth}
            sseConnected={sseConnected}
            sweepDurationMs={sweepDurationMs}
            lastUpdate={lastUpdate}
          />
          <div style={{ borderTop: '1px solid rgba(255,255,255,0.06)', padding: '12px 14px' }}>
            <span style={{ fontSize: '11px', fontWeight: 700, letterSpacing: '1.5px', color: '#999', textTransform: 'uppercase', display: 'block', marginBottom: '6px' }}>Provenance</span>
            <div style={{ fontSize: '10px', color: '#666', lineHeight: 1.5 }}>
              {disabledCount} sources have no live data; {errorCount} are currently failing{health?.failingSources?.length ? ` (${health.failingSources.map(f => f.label).join(', ')})` : ''}.
              Live positions appear only when a provider reports them. Open any event for provider, license, fetch class and confidence.
            </div>
            {liveStatus?.vessels.fetchClass === 'disabled' && (
              <div style={{ fontSize: '10px', color: '#555', marginTop: '6px' }}>AIS disabled: no key configured. No vessel positions are shown.</div>
            )}
          </div>
        </div>
      </div>

      {chatOpen && (
        <div className="ow-chat-wrap">
          <JarvisChat onClose={() => setChatOpen(false)} />
        </div>
      )}

      <div className="ow-right-panel">
        <div style={{ padding: '12px 14px', borderBottom: '1px solid rgba(255,255,255,0.06)', display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
          <span style={{ fontSize: '11px', fontWeight: 700, letterSpacing: '1.5px', color: '#999', textTransform: 'uppercase' }}>Signal Feed</span>
          <span style={{ fontSize: '10px', color: '#555', fontFamily: 'monospace' }}>{feedEvents.length}/{visibleSignals.length}</span>
        </div>
        <LiveFeed events={feedEvents} loading={loading} onSelect={selectFromFeed} onRefresh={() => void loadEvents()} error={error} />
      </div>

      {(stale || error) && (
        <div className="ow-stale-banner">
          <AlertTriangle size={13} />
          {error
            ? error
            : `Last sweep was ${new Date(lastUpdate).toLocaleString()} — data may be stale. Check the source panel for failures.`}
        </div>
      )}

      <MapView
        events={visibleEvents}
        liveTracks={liveTracks}
        liveStatus={liveStatus}
        showAircraft={enabledLayers.has('flight')}
        showVessels={enabledLayers.has('maritime')}
        selected={selected}
        onSelect={setSelected}
        visualMode={visualMode}
        focusToken={focusToken}
      />

      <Ticker
        events={visibleSignals}
        criticalCount={criticalCount}
        lastUpdate={lastUpdate}
        sweepDurationMs={sweepDurationMs}
        sseConnected={sseConnected}
        sseMode={!sseConnected && events.length > 0}
        sourceUrl={apiSourceLink()}
      />
    </div>
  );
}
