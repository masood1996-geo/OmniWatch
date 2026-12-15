'use client';

import React, { useEffect, useMemo, useRef } from 'react';
import Map, {
  Layer,
  Marker,
  NavigationControl,
  Popup,
  Source,
  type MapLayerMouseEvent,
  type MapRef,
} from 'react-map-gl/maplibre';
import {
  Activity, AlertTriangle, BookOpen, Bug, Camera, CloudLightning, Crosshair,
  Database, Factory, Flame, Heart, Lock, MessageSquare, Mountain, Newspaper,
  Radio, Satellite, Shield, Siren, Train, TrendingDown, WifiOff, Wind, Zap,
} from 'lucide-react';
import { ProvenanceRow } from './ProvenanceBadge';
import { hasCoordinates, severityColor } from '../lib/format';
import type { LiveClassStatus, LiveTrack, OmniEvent, Severity } from '../lib/types';

const DARK_MATTER = 'https://basemaps.cartocdn.com/gl/dark-matter-gl-style/style.json';
const SATELLITE_STYLE = {
  version: 8 as const,
  sources: {
    'esri-world-imagery': {
      type: 'raster' as const,
      tiles: [
        'https://server.arcgisonline.com/ArcGIS/rest/services/World_Imagery/MapServer/tile/{z}/{y}/{x}',
      ],
      tileSize: 256,
      attribution: 'Tiles &copy; Esri &mdash; Esri, Maxar, Earthstar Geographics',
      maxzoom: 18,
    },
  },
  layers: [
    {
      id: 'esri-world-imagery-layer',
      type: 'raster' as const,
      source: 'esri-world-imagery',
    },
  ],
};

// Static/high-volume infrastructure layers rendered directly via WebGL GeoJSON
// so every single node displays at 60 FPS without crowding out tactical DOM markers.
const WEBGL_INFRA_SOURCES = new Set(['peeringdb', 'kiwisdr', 'satnogs']);
const DYNAMIC_MARKER_CAP = 650;
const LIVE_AIRCRAFT_CAP = 300;
const LIVE_VESSEL_CAP = 300;

const SEVERITY_ORDER: Record<Severity, number> = { critical: 3, major: 2, moderate: 1, minor: 0 };

function clampMercatorLat(lat: number): number {
  return Math.max(-85, Math.min(85, lat));
}

function numericHeading(val: unknown): number {
  const n = typeof val === 'number' ? val : Number(val);
  return Number.isFinite(n) ? ((n % 360) + 360) % 360 : 0;
}

/** Crisp directional SVG vessel silhouette — replaces bitmap/emoji ship icons. */
export function ShipSvgIcon({
  heading = 0,
  size = 15,
  color = '#22d3ee',
}: {
  heading?: number;
  size?: number;
  color?: string;
}) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="none"
      aria-hidden="true"
      style={{
        display: 'block',
        transform: `rotate(${Math.round(heading)}deg)`,
        filter: `drop-shadow(0 0 4px ${color}99)`,
      }}
    >
      <path
        d="M12 2L17 9.5V19.5L12 22L7 19.5V9.5L12 2Z"
        fill={color}
        fillOpacity="0.88"
        stroke="#02131a"
        strokeWidth="1.4"
        strokeLinejoin="round"
      />
      <rect x="9.6" y="11" width="4.8" height="4.2" rx="0.8" fill="#e0f2fe" fillOpacity="0.9" />
    </svg>
  );
}

/** Crisp directional SVG aircraft silhouette — replaces bitmap/emoji plane icons. */
export function AircraftSvgIcon({
  heading = 0,
  size = 16,
  color = '#60a5fa',
}: {
  heading?: number;
  size?: number;
  color?: string;
}) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="none"
      aria-hidden="true"
      style={{
        display: 'block',
        transform: `rotate(${Math.round(heading)}deg)`,
        filter: `drop-shadow(0 0 4px ${color}aa)`,
      }}
    >
      <path
        d="M12 2L13.7 8.4L21 13.2V15.4L13.7 13.2L13.4 18.2L16.4 20.2V21.8L12 20.5L7.6 21.8V20.2L10.6 18.2L10.3 13.2L3 15.4V13.2L10.3 8.4L12 2Z"
        fill={color}
        stroke="#050b16"
        strokeWidth="1"
        strokeLinejoin="round"
      />
    </svg>
  );
}

function EventIcon({ event, size }: { event: OmniEvent; size: number }) {
  const color = severityColor(event.severity);
  const style = { filter: `drop-shadow(0 0 4px ${color})` };
  const common = { size, color, strokeWidth: 2.2, style };

  // Source-specific crisp icons first so every layer looks distinct.
  if (event.source === 'adsb.lol') {
    return (
      <AircraftSvgIcon
        heading={numericHeading(event.metadata?.heading)}
        size={size + 3}
        color="#f87171"
      />
    );
  }
  if (event.source === 'aisstream' || event.source === 'carrier-ais') {
    const hdg = numericHeading(event.metadata?.trueHeading ?? event.metadata?.cog);
    return (
      <ShipSvgIcon
        heading={hdg}
        size={size + 2}
        color={event.source === 'carrier-ais' ? '#f59e0b' : '#22d3ee'}
      />
    );
  }
  if (event.source === 'osm-military') return <Shield {...common} color="#dc2626" />;
  if (event.source === 'tfl-jamcam' || event.source === 'nyc-dot' || event.source === 'sg-lta') {
    return <Camera {...common} color="#22d3ee" />;
  }
  if (event.source === 'digitraffic') return <Train {...common} color="#a3e635" />;
  if (event.source === 'peeringdb') return <Database {...common} color="#8b5cf6" />;
  if (event.source === 'ioda' || event.source === 'cloudflare-radar') {
    return <WifiOff {...common} color="#f97316" />;
  }
  if (event.source === 'kiwisdr') return <Radio {...common} color="#5eead4" />;
  if (event.source === 'satnogs') return <Satellite {...common} color="#14b8a6" />;

  switch (event.eventType) {
    case 'fire': return <Flame {...common} />;
    case 'firmsfire': return <Flame {...common} color="#ff6b35" />;
    case 'earthquake': return <Activity {...common} />;
    case 'military': return <Crosshair {...common} />;
    case 'flight':
      return <AircraftSvgIcon heading={numericHeading(event.metadata?.heading)} size={size + 2} color="#60a5fa" />;
    case 'conflict': return <AlertTriangle {...common} />;
    case 'weather': return <CloudLightning {...common} />;
    case 'satellite': return <Satellite {...common} color="#818cf8" strokeWidth={2} />;
    case 'maritime': return <ShipSvgIcon heading={0} size={size + 1} color="#06b6d4" />;
    case 'economics': return <TrendingDown {...common} color="#10b981" strokeWidth={2} />;
    case 'radiation': return <Radio {...common} color="#eab308" />;
    case 'volcano': return <Mountain {...common} color="#f43f5e" />;
    case 'airquality': return <Wind {...common} color="#94a3b8" strokeWidth={2} />;
    case 'spaceweather': return <Zap {...common} color="#c084fc" />;
    case 'cyber': return <Bug {...common} color="#f43f5e" />;
    case 'sanctions': return <Lock {...common} color="#dc2626" />;
    case 'health': return <Siren {...common} color="#f97316" />;
    case 'humanitarian': return <Heart {...common} color="#ec4899" />;
    case 'news': return <Newspaper {...common} color="#94a3b8" />;
    case 'social': return <MessageSquare {...common} color="#38bdf8" />;
    case 'technology': return <BookOpen {...common} color="#a855f7" />;
    default: return <Factory {...common} color="#64748b" strokeWidth={2} />;
  }
}

function formatLocation(coords: OmniEvent['coordinates']): string {
  if (!coords || !Number.isFinite(coords.latitude) || !Number.isFinite(coords.longitude)) return 'not geolocated';
  return `${coords.latitude.toFixed(4)}, ${coords.longitude.toFixed(4)}`;
}

class PopupBoundary extends React.Component<{ children: React.ReactNode; onDismiss: () => void }, { failed: boolean }> {
  constructor(props: { children: React.ReactNode; onDismiss: () => void }) {
    super(props);
    this.state = { failed: false };
  }

  static getDerivedStateFromError(): { failed: boolean } {
    return { failed: true };
  }

  componentDidCatch(error: Error): void {
    console.error('[Popup] detail render failed:', error.message);
  }

  render(): React.ReactNode {
    if (this.state.failed) {
      return (
        <div style={{ background: '#111', color: '#fca5a5', padding: '12px', borderRadius: '8px', border: '1px solid rgba(239,68,68,0.4)', fontSize: '11px', maxWidth: '280px' }}>
          Could not render this event&apos;s details.
          <button
            onClick={() => { this.setState({ failed: false }); this.props.onDismiss(); }}
            style={{ marginLeft: '8px', background: 'transparent', border: '1px solid #666', color: '#ccc', borderRadius: '4px', fontSize: '10px', cursor: 'pointer' }}
          >
            Close
          </button>
        </div>
      );
    }
    return this.props.children;
  }
}

export function EventPopupContent({ event }: { event: OmniEvent }) {
  const meta = Object.entries(event.metadata || {})
    .filter(([k, v]) => k !== 'alertDispatched' && v !== null && v !== undefined && String(v).trim() !== '')
    .slice(0, 8);
  return (
    <div style={{ background: '#111', color: '#fff', padding: '16px', borderRadius: '8px', border: '1px solid rgba(255,255,255,0.1)', minWidth: '260px', maxWidth: '340px' }}>
      <div style={{ display: 'flex', alignItems: 'center', gap: '10px', paddingRight: '18px' }}>
        <EventIcon event={event} size={18} />
        <div>
          <div style={{ fontWeight: 700, fontSize: '13px', lineHeight: 1.3 }}>{event.title}</div>
          <div style={{ fontSize: '10px', color: '#666', fontFamily: 'monospace', marginTop: '2px' }}>
            {event.source.toUpperCase()} • {event.severity.toUpperCase()}
          </div>
        </div>
      </div>
      <div style={{ fontSize: '11px', color: '#888', display: 'flex', flexDirection: 'column', gap: '4px', marginTop: '10px' }}>
        <Row label="LOCATION" value={formatLocation(event.coordinates)} />
        <Row label="EVENT TIME" value={event.sourceTimestamp ? new Date(event.sourceTimestamp).toLocaleString() : 'not provided'} />
        {meta.map(([key, val]) => (
          <Row key={key} label={key.toUpperCase()} value={typeof val === 'object' ? JSON.stringify(val) : String(val)} />
        ))}
      </div>
      <ProvenanceRow provenance={event.provenance} />
      {Boolean(event.metadata?.correlation) && (
        <div style={{ marginTop: '8px', padding: '8px', background: 'rgba(239, 68, 68, 0.15)', borderLeft: '2px solid #ef4444', color: '#ef4444', fontSize: '11px', borderRadius: '4px' }}>
          <AlertTriangle size={12} style={{ marginRight: '4px', verticalAlign: 'middle' }} />
          {String(event.metadata.correlation)}
        </div>
      )}
    </div>
  );
}

function Row({ label, value }: { label: string; value: string }) {
  return (
    <div style={{ display: 'flex', justifyContent: 'space-between', gap: '10px', borderBottom: '1px solid #1a1a1a', paddingBottom: '3px' }}>
      <span>{label}</span>
      <span style={{ color: '#ddd', maxWidth: '190px', textAlign: 'right', wordBreak: 'break-word' }}>{value}</span>
    </div>
  );
}

interface PositionedEvent {
  event: OmniEvent;
  lon: number;
  lat: number;
}

interface MapViewProps {
  events: OmniEvent[];
  liveTracks: LiveTrack[];
  liveStatus?: { aircraft: LiveClassStatus; vessels: LiveClassStatus } | null;
  showAircraft: boolean;
  showVessels: boolean;
  selected: OmniEvent | null;
  onSelect: (event: OmniEvent | null) => void;
  visualMode: string;
  focusToken: number;
}

export function MapView({
  events,
  liveTracks,
  liveStatus,
  showAircraft,
  showVessels,
  selected,
  onSelect,
  visualMode,
  focusToken,
}: MapViewProps) {
  const mapRef = useRef<MapRef | null>(null);

  const { dynamicPlotted, infraGeoJson, infraLookup, totalGeolocated } = useMemo(() => {
    const withCoords = events.filter(hasCoordinates);
    const infra: OmniEvent[] = [];
    const dynamic: OmniEvent[] = [];
    for (const ev of withCoords) {
      if (WEBGL_INFRA_SOURCES.has(ev.source)) infra.push(ev);
      else dynamic.push(ev);
    }

    // Prioritize higher-severity dynamic events when above cap, never silently dropping
    // co-located markers (apply tiny golden-angle micro-spiral when points share a cell).
    const sortedDynamic = dynamic.length > DYNAMIC_MARKER_CAP
      ? [...dynamic]
          .sort((a, b) => SEVERITY_ORDER[b.severity] - SEVERITY_ORDER[a.severity])
          .slice(0, DYNAMIC_MARKER_CAP)
      : dynamic;

    const bucketCounts = new globalThis.Map<string, number>();
    const positioned: PositionedEvent[] = sortedDynamic.map(event => {
      const baseLon = event.coordinates!.longitude;
      const baseLat = clampMercatorLat(event.coordinates!.latitude);
      const cellKey = `${baseLat.toFixed(2)},${baseLon.toFixed(2)}`;
      const idx = bucketCounts.get(cellKey) ?? 0;
      bucketCounts.set(cellKey, idx + 1);
      if (idx === 0) {
        return { event, lon: baseLon, lat: baseLat };
      }
      const angle = idx * 2.399963229728653; // golden angle
      const radius = 0.04 * Math.sqrt(idx);
      const lon = Math.max(-179.9, Math.min(179.9, baseLon + radius * Math.cos(angle)));
      const lat = clampMercatorLat(baseLat + radius * Math.sin(angle));
      return { event, lon, lat };
    });

    const lookup = new globalThis.Map<string, OmniEvent>();
    const features = infra.map(ev => {
      lookup.set(ev.id, ev);
      const color =
        ev.source === 'peeringdb'
          ? '#8b5cf6'
          : ev.source === 'kiwisdr'
            ? '#5eead4'
            : '#14b8a6';
      return {
        type: 'Feature' as const,
        geometry: {
          type: 'Point' as const,
          coordinates: [ev.coordinates!.longitude, clampMercatorLat(ev.coordinates!.latitude)],
        },
        properties: {
          id: ev.id,
          color,
        },
      };
    });

    return {
      dynamicPlotted: positioned,
      infraGeoJson: { type: 'FeatureCollection' as const, features },
      infraLookup: lookup,
      totalGeolocated: withCoords.length,
    };
  }, [events]);

  const visibleAircraft = useMemo(
    () => (showAircraft ? liveTracks.filter(t => t.type === 'aircraft').slice(0, LIVE_AIRCRAFT_CAP) : []),
    [liveTracks, showAircraft],
  );
  const visibleVessels = useMemo(
    () => (showVessels ? liveTracks.filter(t => t.type === 'vessel').slice(0, LIVE_VESSEL_CAP) : []),
    [liveTracks, showVessels],
  );

  useEffect(() => {
    if (!selected || !hasCoordinates(selected) || !mapRef.current) return;
    try {
      const currentZoom = typeof mapRef.current.getZoom === 'function' ? mapRef.current.getZoom() : 4;
      mapRef.current.flyTo({
        center: [selected.coordinates!.longitude, clampMercatorLat(selected.coordinates!.latitude)],
        zoom: Math.max(4, currentZoom),
        duration: 900,
      });
    } catch (err) {
      console.warn('[Map] flyTo failed for', selected.id, (err as Error).message);
    }
  }, [selected, focusToken]);

  const handleMapClick = (e: MapLayerMouseEvent) => {
    const feat = e.features?.[0];
    const id = feat?.properties?.id;
    if (typeof id === 'string') {
      const found = infraLookup.get(id);
      if (found) {
        onSelect(found);
      }
    }
  };

  const mapStyle = visualMode === 'satellite' ? SATELLITE_STYLE : DARK_MATTER;
  const filterClass = visualMode === 'flir' || visualMode === 'nvg' || visualMode === 'crt' ? `map-style-${visualMode}` : '';
  const totalPlottedEvents = dynamicPlotted.length + infraGeoJson.features.length;
  const unmappedCount = Math.max(0, events.length - totalGeolocated);
  const aircraftProvider = liveStatus?.aircraft.provider || 'adsb.lol (global hubs)';
  const aircraftLicense = liveStatus?.aircraft.license || 'ODbL 1.0 (adsb.lol)';

  return (
    <div className={filterClass} style={{ width: '100%', height: '100%', position: 'absolute', top: 0, left: 0 }}>
      <Map
        ref={mapRef}
        initialViewState={{ longitude: 10, latitude: 25, zoom: 2.3 }}
        mapStyle={mapStyle}
        style={{ width: '100%', height: '100%' }}
        interactiveLayerIds={['infra-points']}
        onClick={handleMapClick}
      >
        <NavigationControl position="bottom-right" />

        <Source id="infra-source" type="geojson" data={infraGeoJson}>
          <Layer
            id="infra-points"
            type="circle"
            paint={{
              'circle-radius': ['interpolate', ['linear'], ['zoom'], 2, 3.2, 6, 5.2, 10, 7],
              'circle-color': ['get', 'color'],
              'circle-opacity': 0.8,
              'circle-stroke-width': 1,
              'circle-stroke-color': '#050505',
            }}
          />
        </Source>

        {dynamicPlotted.map(({ event, lon, lat }) => (
          <Marker
            key={`marker-${event.id}`}
            longitude={lon}
            latitude={lat}
            anchor="center"
            onClick={e => { e.originalEvent.stopPropagation(); onSelect(event); }}
          >
            <div style={{ cursor: 'crosshair', padding: '2px' }} title={event.title}>
              <EventIcon event={event} size={event.severity === 'critical' ? 18 : 13} />
            </div>
          </Marker>
        ))}

        {visibleAircraft.map(track => (
          <Marker
            key={`live-${track.id}`}
            longitude={track.lon}
            latitude={clampMercatorLat(track.lat)}
            anchor="center"
            onClick={e => {
              e.originalEvent.stopPropagation();
              onSelect({
                id: track.id,
                source: aircraftProvider.toLowerCase().includes('opensky') ? 'opensky-live' : 'adsb-live',
                title: `${track.callsign} | ${track.speed} kts${track.altitude ? ` | ${track.altitude.toLocaleString()} ft` : ''}`,
                severity: 'minor',
                eventType: 'flight',
                timestamp: new Date(track.timestamp).toISOString(),
                sourceTimestamp: new Date(track.timestamp).toISOString(),
                coordinates: { longitude: track.lon, latitude: track.lat },
                metadata: {
                  callsign: track.callsign,
                  speed: `${track.speed} kts`,
                  altitude: track.altitude ? `${track.altitude.toLocaleString()} ft` : 'N/A',
                  heading: `${Math.round(track.heading)}°`,
                  aircraft: track.origin || 'Unknown',
                  tracking: 'LIVE',
                },
                provenance: {
                  fetchClass: 'live',
                  fetchedAt: new Date(track.timestamp).toISOString(),
                  sourceTimestamp: new Date(track.timestamp).toISOString(),
                  provider: aircraftProvider,
                  sourceId: aircraftProvider.toLowerCase().includes('opensky') ? 'opensky' : 'adsb',
                  license: aircraftLicense,
                  attribution: aircraftProvider,
                  confidence: 0.9,
                },
              });
            }}
          >
            <div
              style={{ cursor: 'pointer', padding: '2px' }}
              title={`${track.callsign} · ${track.speed} kts${track.altitude ? ` · ${track.altitude.toLocaleString()} ft` : ''}`}
            >
              <AircraftSvgIcon heading={track.heading} size={15} color="#60a5fa" />
            </div>
          </Marker>
        ))}

        {visibleVessels.map(track => (
          <Marker
            key={`live-${track.id}`}
            longitude={track.lon}
            latitude={clampMercatorLat(track.lat)}
            anchor="center"
            onClick={e => {
              e.originalEvent.stopPropagation();
              onSelect({
                id: track.id,
                source: 'ais-live',
                title: `${track.callsign} | ${track.speed} kts`,
                severity: 'minor',
                eventType: 'maritime',
                timestamp: new Date(track.timestamp).toISOString(),
                sourceTimestamp: null,
                coordinates: { longitude: track.lon, latitude: track.lat },
                metadata: {
                  vessel: track.callsign,
                  mmsi: track.mmsi,
                  speed: `${track.speed} kts`,
                  heading: `${Math.round(track.heading)}°`,
                  tracking: 'AIS live snapshot',
                },
                provenance: {
                  fetchClass: 'live',
                  fetchedAt: new Date(track.timestamp).toISOString(),
                  sourceTimestamp: null,
                  provider: 'AISStream.io',
                  sourceId: 'aisstream',
                  license: 'AISStream terms (attribution)',
                  attribution: 'AISStream.io',
                  confidence: 0.75,
                },
              });
            }}
          >
            <div
              style={{ cursor: 'pointer', padding: '2px' }}
              title={`${track.callsign} · ${track.speed} kts`}
            >
              <ShipSvgIcon
                heading={track.heading}
                size={14}
                color={track.speed > 1 ? '#22d3ee' : '#14b8a6'}
              />
            </div>
          </Marker>
        ))}

        {selected && hasCoordinates(selected) && (
          <Popup
            longitude={selected.coordinates!.longitude}
            latitude={clampMercatorLat(selected.coordinates!.latitude)}
            anchor="top"
            onClose={() => onSelect(null)}
            closeOnClick={false}
            focusAfterOpen={false}
            maxWidth="360px"
          >
            <PopupBoundary onDismiss={() => onSelect(null)}>
              <EventPopupContent event={selected} />
            </PopupBoundary>
          </Popup>
        )}
      </Map>
      {selected && !hasCoordinates(selected) && (
        <div className="ow-detail-float">
          <div style={{ position: 'relative' }}>
            <button
              type="button"
              aria-label="Close event details"
              onClick={() => onSelect(null)}
              style={{ position: 'absolute', top: '8px', right: '8px', zIndex: 10, background: 'transparent', border: 'none', color: '#888', fontSize: '18px', cursor: 'pointer', padding: '2px 6px' }}
            >
              ×
            </button>
            <PopupBoundary onDismiss={() => onSelect(null)}>
              <EventPopupContent event={selected} />
            </PopupBoundary>
          </div>
        </div>
      )}
      <div style={{ position: 'absolute', top: '92px', right: '304px', zIndex: 5, fontSize: '9px', color: '#888', fontFamily: 'monospace', textAlign: 'right', pointerEvents: 'none', textShadow: '0 1px 3px #000' }}>
        {totalPlottedEvents} mapped · {visibleAircraft.length} air · {visibleVessels.length} sea
        {unmappedCount > 0 && <div>{unmappedCount} non-geolocated (in feed)</div>}
      </div>
    </div>
  );
}
