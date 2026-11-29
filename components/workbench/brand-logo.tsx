'use client'

import { useId } from 'react'

export interface BrandLockupProps {
  className?: string
}

export interface BrandMarkProps {
  size?: number
  className?: string
}

/**
 * Lockup 04: Full "Openfans Face" horizontal wordmark with the optical blue-core O ring.
 * Uses CSS custom properties for theme-aware orb & accent colors so SSR and light/dark
 * switching remain hydration-safe.
 */
export function BrandLockup({ className }: BrandLockupProps) {
  const uid = useId().replace(/:/g, '')
  const orbGlowId = `brand-orb-glow-${uid}`
  const orbCoreId = `brand-orb-core-${uid}`

  return (
    <span className={className ? `home-brand-lockup ${className}` : 'home-brand-lockup'}>
      <span className="sr-only">Openfans Face</span>
      <span className="home-brand-lockup-visual" aria-hidden="true">
        <svg
          className="home-brand-o"
          viewBox="0 0 48 48"
          width="15"
          height="15"
          fill="none"
          aria-hidden="true"
        >
          <defs>
            <radialGradient id={orbGlowId} cx="50%" cy="50%" r="50%">
              <stop offset="0%" stopColor="var(--brand-orb-mid)" stopOpacity="0.48" />
              <stop offset="62%" stopColor="var(--brand-orb-end)" stopOpacity="0.14" />
              <stop offset="100%" stopColor="var(--brand-orb-end)" stopOpacity="0" />
            </radialGradient>
            <radialGradient id={orbCoreId} cx="38%" cy="32%" r="68%">
              <stop offset="0%" stopColor="var(--brand-orb-start)" />
              <stop offset="48%" stopColor="var(--brand-orb-mid)" />
              <stop offset="100%" stopColor="var(--brand-orb-end)" />
            </radialGradient>
          </defs>
          <circle cx="24" cy="24" r="13.5" fill={`url(#${orbGlowId})`} />
          <circle cx="24" cy="24" r="7" fill={`url(#${orbCoreId})`} />
          <circle cx="21.8" cy="21.8" r="1.9" fill="#ffffff" fillOpacity="0.76" />
          <path
            fillRule="evenodd"
            clipRule="evenodd"
            d="M 24 3 A 21 21 0 1 1 23.99 3 Z M 24 11.5 A 12.5 12.5 0 1 0 24.01 11.5 Z"
            fill="currentColor"
          />
        </svg>
        <span className="home-brand-wordmark">
          penfans<span className="home-brand-wordmark-accent">Face</span>
        </span>
      </span>
    </span>
  )
}

/**
 * Compact sculpted "OF" macOS squircle mark (the icon twin of Lockup 04),
 * used in the collapsed sidebar rail and mobile header.
 */
export function BrandMark({ size = 28, className }: BrandMarkProps) {
  const uid = useId().replace(/:/g, '')
  const clipId = `brand-mark-clip-${uid}`
  const baseId = `brand-mark-base-${uid}`
  const glowId = `brand-mark-glow-${uid}`
  const bevelId = `brand-mark-bevel-${uid}`
  const metalId = `brand-mark-metal-${uid}`
  const orbGlowId = `brand-mark-orb-glow-${uid}`
  const orbCoreId = `brand-mark-orb-core-${uid}`

  return (
    <span className={className ? `home-brand-squircle ${className}` : 'home-brand-squircle'}>
      <svg
        viewBox="0 0 512 512"
        width={size}
        height={size}
        fill="none"
        aria-hidden="true"
      >
        <defs>
          <clipPath id={clipId}>
            <path d="M 256 8 C 480 8 504 32 504 256 C 504 480 480 504 256 504 C 32 504 8 480 8 256 C 8 32 32 8 256 8 Z" />
          </clipPath>
          <linearGradient id={baseId} x1="256" y1="8" x2="256" y2="504" gradientUnits="userSpaceOnUse">
            <stop offset="0%" stopColor="#26262c" />
            <stop offset="52%" stopColor="#121216" />
            <stop offset="100%" stopColor="#08080a" />
          </linearGradient>
          <radialGradient id={glowId} cx="50%" cy="28%" r="60%">
            <stop offset="0%" stopColor="#ffffff" stopOpacity="0.14" />
            <stop offset="55%" stopColor="#ffffff" stopOpacity="0.03" />
            <stop offset="100%" stopColor="#ffffff" stopOpacity="0" />
          </radialGradient>
          <linearGradient id={bevelId} x1="256" y1="8" x2="256" y2="504" gradientUnits="userSpaceOnUse">
            <stop offset="0%" stopColor="#ffffff" stopOpacity="0.30" />
            <stop offset="35%" stopColor="#ffffff" stopOpacity="0.09" />
            <stop offset="78%" stopColor="#ffffff" stopOpacity="0.04" />
            <stop offset="100%" stopColor="#ffffff" stopOpacity="0.10" />
          </linearGradient>
          <linearGradient id={metalId} x1="256" y1="148" x2="256" y2="364" gradientUnits="userSpaceOnUse">
            <stop offset="0%" stopColor="#ffffff" />
            <stop offset="52%" stopColor="#e4e6ee" />
            <stop offset="100%" stopColor="#a8aebc" />
          </linearGradient>
          <radialGradient id={orbGlowId} cx="50%" cy="50%" r="50%">
            <stop offset="0%" stopColor="#38bdf8" stopOpacity="0.48" />
            <stop offset="60%" stopColor="#2563eb" stopOpacity="0.16" />
            <stop offset="100%" stopColor="#2563eb" stopOpacity="0" />
          </radialGradient>
          <radialGradient id={orbCoreId} cx="38%" cy="32%" r="68%">
            <stop offset="0%" stopColor="#7dd3fc" />
            <stop offset="48%" stopColor="#38bdf8" />
            <stop offset="100%" stopColor="#2563eb" />
          </radialGradient>
        </defs>
        <g clipPath={`url(#${clipId})`}>
          <path
            d="M 256 8 C 480 8 504 32 504 256 C 504 480 480 504 256 504 C 32 504 8 480 8 256 C 8 32 32 8 256 8 Z"
            fill={`url(#${baseId})`}
          />
          <rect x="0" y="0" width="512" height="512" fill={`url(#${glowId})`} />
          <circle cx="184" cy="256" r="44" fill={`url(#${orbGlowId})`} />
          <circle cx="184" cy="256" r="24" fill={`url(#${orbCoreId})`} />
          <circle cx="177" cy="249" r="6" fill="#ffffff" fillOpacity="0.65" />
          <path
            fillRule="evenodd"
            d="M 184 148 A 108 108 0 1 1 183.99 148 Z M 184 192 A 64 64 0 1 0 184.01 192 Z"
            fill={`url(#${metalId})`}
          />
          <path
            d="M 328 148 H 424 A 12 12 0 0 1 436 160 V 178 A 12 12 0 0 1 424 190 H 360 V 236 H 400 A 12 12 0 0 1 412 248 V 264 A 12 12 0 0 1 400 276 H 360 V 352 A 12 12 0 0 1 348 364 H 328 A 12 12 0 0 1 316 352 V 160 A 12 12 0 0 1 328 148 Z"
            fill={`url(#${metalId})`}
          />
          <path
            d="M 256 8 C 480 8 504 32 504 256 C 504 480 480 504 256 504 C 32 504 8 480 8 256 C 8 32 32 8 256 8 Z"
            stroke={`url(#${bevelId})`}
            strokeWidth="3"
          />
        </g>
        <path
          d="M 256 8 C 480 8 504 32 504 256 C 504 480 480 504 256 504 C 32 504 8 480 8 256 C 8 32 32 8 256 8 Z"
          stroke="#000000"
          strokeOpacity="0.35"
          strokeWidth="1.5"
        />
      </svg>
    </span>
  )
}
