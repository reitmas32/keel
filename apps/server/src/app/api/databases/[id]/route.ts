import { getContext } from "@/lib/context";
import { databaseHandlers } from "@/lib/database-api";
import { withRequestLog } from "@/lib/request-log";

export const dynamic = "force-dynamic";

type Params = { params: Promise<{ id: string }> };

async function handleGET(request: Request, { params }: Params) {
  return databaseHandlers.get(await getContext(), request, (await params).id);
}

async function handlePATCH(request: Request, { params }: Params) {
  return databaseHandlers.update(await getContext(), request, (await params).id);
}

async function handleDELETE(request: Request, { params }: Params) {
  return databaseHandlers.unlink(await getContext(), request, (await params).id);
}

export const GET = withRequestLog(handleGET);
export const PATCH = withRequestLog(handlePATCH);
export const DELETE = withRequestLog(handleDELETE);
