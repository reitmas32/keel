import { getContext } from "@/lib/context";
import { databaseHandlers } from "@/lib/database-api";
import { withRequestLog } from "@/lib/request-log";

export const dynamic = "force-dynamic";

async function handleDELETE(request: Request, { params }: { params: Promise<{ id: string; role: string }> }) {
  const { id, role } = await params;
  return databaseHandlers.revokeRole(await getContext(), request, id, role);
}

async function handlePATCH(request: Request, { params }: { params: Promise<{ id: string; role: string }> }) {
  const { id, role } = await params;
  return databaseHandlers.updateRole(await getContext(), request, id, role);
}

export const DELETE = withRequestLog(handleDELETE);
export const PATCH = withRequestLog(handlePATCH);
