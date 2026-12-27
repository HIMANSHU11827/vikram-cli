import { cn } from '@/lib/utils'
import { useTheme } from '@/themes'

// Brand badge: the Vikram monogram mark in a theme-aware squircle.
// Size via className (default size-14).
export function BrandMark({ className, ...props }: React.ComponentProps<'span'>) {
  const { renderedMode } = useTheme()
  const dark = renderedMode === 'dark'

  return (
    <span className={cn('inline-flex size-14 shrink-0 items-center justify-center', className)} {...props}>
      <svg
        aria-hidden="true"
        className="size-full"
        fill="none"
        viewBox="0 0 64 64"
        xmlns="http://www.w3.org/2000/svg"
      >
        <rect fill={dark ? '#0d1117' : '#ffffff'} height="64" rx="16" width="64" />
        <rect
          height="60"
          rx="14"
          stroke={dark ? '#ffffff' : '#0d1117'}
          strokeOpacity={dark ? '0.14' : '0.12'}
          strokeWidth="1.5"
          width="60"
          x="2"
          y="2"
        />
        <path d="M18 19L32 47L46 19H38.5L32 32.5L25.5 19H18Z" fill={dark ? '#f8fafc' : '#0d1117'} />
        <circle cx="32" cy="17" fill={dark ? '#60a5fa' : '#2563eb'} r="2.5" />
      </svg>
    </span>
  )
}
