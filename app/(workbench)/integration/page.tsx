import { redirect } from 'next/navigation'
import { loadQueue } from '@/lib/integration'
import LegacyIntegrationPage from '@/components/review/legacy-integration'

export const dynamic = 'force-dynamic'

export default async function IntegrationPage({
  searchParams,
}: {
  searchParams?: Promise<{ legacy?: string | string[] }>
}) {
  const params = searchParams ? await searchParams : {}
  const legacyParam = Array.isArray(params.legacy) ? params.legacy[0] : params.legacy
  const queueLength = (() => {
    try {
      return loadQueue().length
    } catch {
      return 0
    }
  })()

  if (legacyParam === '1' || queueLength > 0) {
    return <LegacyIntegrationPage />
  }

  redirect('/operations?tab=tasks&view=archive')
}
