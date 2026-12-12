import { PersonWorkbench } from '@/components/persons/workbench'

export default async function PersonsPage({searchParams}:{searchParams:Promise<{kind?:string;name?:string}>}) {
  const sp=await searchParams
  return <PersonWorkbench initialName={sp.name||''} initialKind={sp.kind==='channel'?'channel':'creator'}/>
}
