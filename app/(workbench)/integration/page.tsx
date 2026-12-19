import { redirect } from 'next/navigation'

export default function IntegrationRedirectPage() {
  redirect('/operations?tab=tasks&view=archive')
}
