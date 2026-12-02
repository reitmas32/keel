import { getContext } from "@/lib/context";
import { databaseHandlers } from "@/lib/database-api";
import { withRequestLog } from "@/lib/request-log";

export const dynamic = "force-dynamic";

type Params = { params: Promise<{ id: string }> };

async function handlePUT(request: Request, { params }: Params) {
  return databaseHandlers.setAdmin(await getContext(), request, (await params).id);
}

async function handleDELETE(request: Request, { params }: Params) {
  return databaseHandlers.clearAdmin(await getContext(), request, (await params).id);
}

export const PUT = withRequestLog(handlePUT);
export const DELETE = withRequestLog(handleDELETE);
