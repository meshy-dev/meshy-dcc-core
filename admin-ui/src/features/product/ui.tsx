/// Small building blocks shared by the user-facing pages.

import { useState, type ReactNode } from 'react';

import type { InterpolationValues, MessageKey } from '../../i18n';
import { AGENT_LOGOS, DCC_LOGOS } from './catalog';

export type T = (key: MessageKey, values?: InterpolationValues) => string;

// ── Icons (24px grid, drawn with currentColor) ───────────────────────────────

const PATHS = {
  overview: <path d="M4 4h6v6H4zM14 4h6v6h-6zM4 14h6v6H4zM14 14h6v6h-6z" />,
  library: <path d="M7 18a4.6 4.4 0 0 1 0-9 5 4.500 0 0 1 11 2h1a3.500 3.500 0 0 1 0 7h-1M9 15l3-3 3 3M12 12v9" />,
  connectors: <path d="M12 3l8 4.500v9L12 21l-8-4.500v-9zM12 12l8-4.500M12 12v9M12 12L4 7.500" />,
  agents: <path d="M8 9l3 3-3 3M13 15h3M4 5h16v14H4z" />,
  docs: <path d="M6 4h11a1 1 0 0 1 1 1v14a1 1 0 0 1-1 1H6a1 1 0 0 1-1-1V5a1 1 0 0 1 1-1zM9 8h6M9 12h6" />,
  website: <><circle cx="12" cy="12" r="9" /><path d="M3 12h18M12 3a14 14 0 0 1 0 18M12 3a14 14 0 0 0 0 18" /></>,
  folder: <path d="M5 19h14a2 2 0 0 0 2-2V9a2 2 0 0 0-2-2h-7L9 4H5a2 2 0 0 0-2 2v11a2 2 0 0 0 2 2z" />,
  settings: <><path d="M4 8h10M18 8h2M4 16h2M10 16h10" /><circle cx="16" cy="8" r="2" /><circle cx="8" cy="16" r="2" /></>,
  skills: <path d="M13 3v7h6l-8 11v-7H5z" />,
  developer: <path d="m8 8-4 4 4 4M16 8l4 4-4 4" />,
  chevronLeft: <path d="m15 6-6 6 6 6" />,
  chevronRight: <path d="m9 6 6 6-6 6" />,
  chevronDown: <path d="m6 9 6 6 6-6" />,
  external: <path d="M7 17 17 7M8 7h9v9" />,
  search: <><circle cx="11" cy="11" r="7" /><path d="m20 20-4-4" /></>,
  copy: <><rect x="8" y="8" width="12" height="12" rx="2" /><path d="M16 8V5a1 1 0 0 0-1-1H5a1 1 0 0 0-1 1v10a1 1 0 0 0 1 1h3" /></>,
  check: <path d="m5 12 5 5 9-10" />,
  sparkle: <path d="M12 3v3M12 18v3M3 12h3M18 12h3M5.6 5.6l2.1 2.1M16.3 16.3l2.1 2.1M5.6 18.4l2.1-2.1M16.3 7.7l2.1-2.1" />,
} as const;

export type IconName = keyof typeof PATHS | 'bulb';

export function Icon({ name, size = 16, stroke = 1.8 }: { name: IconName; size?: number; stroke?: number }) {
  if (name === 'bulb') {
    return (
      <svg width={size} height={size} viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
        <path d="M12 2a7 7 0 0 0-4 12.74V17a1 1 0 0 0 1 1h6a1 1 0 0 0 1-1v-2.26A7 7 0 0 0 12 2zM9 20h6v1a1 1 0 0 1-1 1h-4a1 1 0 0 1-1-1z" />
      </svg>
    );
  }
  return (
    <svg width={size} height={size} viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth={stroke}
      strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
      {PATHS[name]}
    </svg>
  );
}

// ── Logos ─────────────────────────────────────────────────────────────────────

function LogoImage({ src, mono, name, size }: { src?: string; mono?: boolean; name: string; size: number }) {
  if (!src) {
    // No official logo: the initial stands in, so lists keep their rhythm.
    return (
      <span className="pd-avatar" style={{ width: size, height: size }} aria-hidden="true">
        {name.slice(0, 1).toUpperCase()}
      </span>
    );
  }
  return <img src={src} alt="" width={size} height={size} className={mono ? 'pd-logo pd-mono' : 'pd-logo'} />;
}

export function DccLogo({ dccType, name, size = 20 }: { dccType: string; name: string; size?: number }) {
  return <LogoImage src={DCC_LOGOS[dccType]} name={name} size={size} />;
}

export function AgentLogo({ id, name, size = 20 }: { id: string; name: string; size?: number }) {
  return <LogoImage {...AGENT_LOGOS[id]} name={name} size={size} />;
}

// ── Controls ──────────────────────────────────────────────────────────────────

export function Tag({ tone, children }: { tone: 'ok' | 'warn' | 'info' | 'muted'; children: ReactNode }) {
  return <span className={`pd-tag ${tone}`}>{children}</span>;
}

export function Switch({ checked, label, disabled, busy, onChange }: {
  checked: boolean;
  label: string;
  disabled?: boolean;
  busy?: boolean;
  onChange: (next: boolean) => void;
}) {
  return (
    <button type="button" role="switch" className="pd-switch" aria-checked={checked} aria-label={label}
      aria-busy={busy} disabled={disabled} onClick={() => onChange(!checked)}>
      <span className={busy ? 'pd-spinner' : undefined} />
    </button>
  );
}

async function copyText(text: string): Promise<boolean> {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    return false;
  }
}

export function CopyButton({ text, t, label, size = 'sm', className = 'secondary' }: {
  text: string;
  t: T;
  label?: string;
  size?: 'sm' | 'md';
  className?: string;
}) {
  const [copied, setCopied] = useState(false);
  return (
    <button
      type="button"
      className={`pd-btn ${size === 'sm' ? 'sm' : ''} ${className}`}
      onClick={async () => {
        if (await copyText(text)) {
          setCopied(true);
          window.setTimeout(() => setCopied(false), 1600);
        }
      }}
    >
      <Icon name={copied ? 'check' : 'copy'} size={14} />
      {copied ? t('product.action.copied') : (label ?? t('product.action.copy'))}
    </button>
  );
}

/// A shell command the user can copy.
export function Command({ text, t }: { text: string; t: T }) {
  return (
    <div className="pd-code">
      <code>{text}</code>
      <CopyButton text={text} t={t} />
    </div>
  );
}

export function ExternalLink({ href, className, children }: { href: string; className?: string; children: ReactNode }) {
  return (
    <a href={href} className={className} target="_blank" rel="noopener noreferrer">
      {children}
    </a>
  );
}

/// A Meshy service region as the sign-in menu names it.
export function regionName(region: string, t: T): string {
  return region === 'global' ? t('product.cloud.regionGlobal') : region === 'cn' ? t('product.cloud.regionCn') : region;
}

/// "2 h 14 min", "5 min", "40 s".
export function formatDuration(secs: number, t: T): string {
  const s = Math.max(0, Math.floor(secs));
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  if (h > 0) return t('product.time.hm', { h, m });
  if (m > 0) return t('product.time.m', { m });
  return t('product.time.s', { s });
}

/// Pages reached from the browser on another computer are read-only for changes.
export function isLocalPage(): boolean {
  const host = window.location.hostname.replace(/^\[|\]$/g, '');
  return host === 'localhost' || host.endsWith('.localhost') || host === '::1' || /^127\./.test(host);
}
