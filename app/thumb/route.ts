import fs from "fs"
import {acceptedAttemptThumbnail} from "@/lib/processing-artifacts"
import { NextRequest, NextResponse } from "next/server"

export async function GET(req: NextRequest) {
  const p = req.nextUrl.searchParams.get("p")
  if (!p) return NextResponse.json({ error: "p required" }, { status: 400 })
  if (!(await acceptedAttemptThumbnail(p))) return NextResponse.json({ error: "not found" }, { status: 404 })
  try {
    const st = await fs.promises.stat(/*turbopackIgnore: true*/ p)
    if (!st.isFile()) return NextResponse.json({ error: "not found" }, { status: 404 })
    const buf = await fs.promises.readFile(/*turbopackIgnore: true*/ p)
    return new NextResponse(buf, { headers: { "Content-Type": "image/jpeg", "Cache-Control": "private, no-store" } })
  } catch {
    return NextResponse.json({ error: "not found" }, { status: 404 })
  }
}
